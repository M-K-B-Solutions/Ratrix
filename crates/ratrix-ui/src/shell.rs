//! Root GPUI application shell, App-level ForegroundCoordinator, and window bootstrap.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

use gpui::{
    actions, div, prelude::*, px, size, App, AsyncApp, Bounds, ClipboardItem, Context, Entity,
    FocusHandle, Focusable, FontWeight, Global, KeyBinding, KeyDownEvent, ListAlignment, ListState,
    MouseButton, MouseMoveEvent, PathPromptOptions, Pixels, QuitMode, RenderImage, ScrollEvent,
    SharedString, Subscription, TitlebarOptions, Window, WindowBounds, WindowHandle, WindowId,
    WindowOptions, WindowVisibility,
};
use ratrix_core::{
    format_typing_summary, mxid_localpart, sniff_audio_mime,
    state::{CallNotificationType, IncomingCallState, REMOTE_TYPING_EXPIRY_TTL},
    validate_matrix_user_id, validate_soundboard_audio_mime, AccountDeviceItem, AppState,
    AuthState, CoreCommand, CoreEvent, LayoutMode, LightboxMediaSource, RecoveryState,
    RedactedSecret, RoomAliasAction, RoomMemberItem, SecretString, SyncLifecycle,
    TimelineEventItem, UiBridge, VerificationPhase, MAX_SOUNDBOARD_UPLOAD_BYTES,
    SYNTHETIC_DM_SPACE_ID,
};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    components::text_input::{bind_text_input_keys, InputEvent, MonoTextInput},
    composer_state::{
        decide_draft_hydration, DraftDebounceStep, DraftDebounceTimer, DraftSyncTracker,
        PendingRoomDraft, StagedAttachmentQueue, VoiceNoteRecorderUiState,
    },
    desktop_bridge::{
        resolve_window_close_action, should_emit_desktop_notification,
        should_keep_alive_on_window_close, ActivationTokenSinkFn, DesktopBridge, DesktopCommand,
        DesktopEvent, ForegroundTrayInit, RingtoneKind, StagedAttachment, WindowCloseAction,
    },
    foreground_tray::{ForegroundTraySlot, TrayUpdate},
    fullscreen_chrome::{
        FullscreenChromePinContext, FullscreenChromeState, FullscreenChromeTimerOutcome,
    },
    layouts::{
        layout_a::render_layout_a,
        layout_b::render_layout_b,
        layout_c::render_layout_c,
        shared::{
            clamp_layout_b_drawer_width, clamp_stage_split_ratio,
            compute_dragged_layout_b_drawer_width, compute_dragged_stage_split_ratio,
            render_room_header_actions_popover, render_sidebar_room_context_menu,
            render_space_header_actions_popover, render_voice_details_popover,
            DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX, DEFAULT_STAGE_SPLIT_RATIO,
        },
    },
    lightbox::{
        apply_decoded_lightbox_image, apply_lightbox_error, compute_lightbox_base_size,
        lightbox_canvas_size, render_lightbox_overlay, LightboxState, LIGHTBOX_TOOLBAR_HEIGHT,
        LIGHTBOX_WHEEL_STEP_PX,
    },
    media_assets::{
        decode_bytes_to_render_image, probe_image_dimensions, UiImageCache, MAX_SOURCE_DIMENSION,
    },
    mention_autocomplete::{
        build_mention_replacement, collect_mention_candidates, extract_mention_trigger,
        rank_mention_candidates, MentionCandidate, MentionTrigger, MAX_MENTION_CANDIDATES,
    },
    modals::{
        dm_modal::{render_dm_modal, DmModalFormState},
        gpu_setup_modal::{render_gpu_setup_modal, GpuSetupFormState},
        pack_manager_modal::{render_pack_manager_modal, PackManagerFormState, StagedPackImage},
        quick_jump_modal::render_quick_jump_modal,
        room_modal::{
            render_room_modal, validate_create_room_form, validate_join_room_target,
            RoomModalFormState,
        },
        room_settings_modal::{
            render_room_settings_modal, RoomSettingsFormState, RoomSettingsModalState,
        },
        settings_modal::{
            can_submit_recovery_key, render_settings_modal, RecoveryResetConfirmState, SettingsTab,
        },
        space_invite_modal::{
            can_invite_to_space, render_space_invite_modal, resolve_space_invite_manual_mxid,
            SpaceInviteModalFormState,
        },
        space_modal::{
            render_create_space_modal, validate_create_space_form, validate_join_space_input,
            CreateSpaceFormState,
        },
        space_settings_modal::{
            can_edit_space_profile, can_manage_space_children, is_space_settings_busy,
            render_space_settings_modal, SpaceSettingsModalState, SpaceSettingsTab,
        },
        user_profile_modal::{render_user_profile_modal, UserProfileTarget},
        verification_modal::{
            map_verification_phase_ui, render_verification_modal, should_show_verification_banner,
            verification_initiated_by_us, VerificationFormState,
        },
    },
    perf_state::{build_perf_state_snapshot, PerfStateEmitter, PerfStateSinkFn},
    quick_jump::{
        plan_quick_switcher_activation_with_call_state, quick_switcher_clamp_index,
        quick_switcher_move_next, quick_switcher_move_prev, rank_quick_switcher_targets,
        QuickSwitcherItem, RecentNavHistory,
    },
    repaint_gate::{mic_meter_needs_repaint, TelemetrySlot, TelemetrySurface},
    rtc_bridge::{
        is_local_preview_stream_key, local_preview_stream_key, should_show_dual_gpu_modal,
        RtcViewBridge, RtcViewCommand, RtcViewEvent, UiCallTakeoverPrompt, UiMicMeter, UiRtcState,
        UiVideoFrameReceiver,
    },
    shortcode_autocomplete::{
        build_completion_replacement, extract_shortcode_trigger, rank_shortcode_candidates,
        ShortcodeCandidate, ShortcodeTrigger, MAX_AUTOCOMPLETE_CANDIDATES,
    },
    style::{
        modal_scrim_bg, mono_cta_button, mono_e2ee_clickable_badge, mono_ghost_button, mono_rgb,
        mono_toggle_button, render_connection_health_pill, semantic_danger_button, semantic_rgb,
        tactile_hard_shadow,
    },
    timeline_state::{
        compute_row_date_dividers, compute_row_groupings_with_dividers,
        compute_row_groupings_with_dividers_and_unread, compute_timeline_sync_ops,
        format_read_receipts_summary, infer_mime_type, reconcile_timeline_scroll_anchor,
        resolve_timeline_jump_target_index, resolve_unread_divider_target_index,
        should_show_unread_divider_before, TimelineRowFingerprint, TimelineRowGrouping,
        TimelineScrollAnchorAction, TimelineSyncOp,
    },
    typing_idle::{TypingIdleStep, TypingIdleTimer},
    viewport_report::RemoteViewportAggregator,
    views::{
        account_settings::{validate_ignore_user_input, AccountSettingsState},
        call_stage::{
            build_toggle_screenshare_audio_command, collect_call_participants, render_call_stage,
            render_local_preview_context_menu, render_remote_stream_context_menu,
            CallStageOverride, RemoteStreamContextMenuState, ScreenshareAudioWarningState,
        },
        emoji_picker::{EmojiPickerState, PickerTarget},
        encoder_rack::{
            render_encoder_rack_overlay, should_refresh_targets_on_encoder_rack_action,
            EncoderRackFormState, EncoderRackTab,
        },
        login_view::{
            is_allowed_browser_url, render_login_screen, resolve_create_account_action,
            resolve_login_submit_action, validate_homeserver_input, validate_login_form_detailed,
            CreateAccountAction, LoginAuthMode, LoginField, LoginFormState, LoginSubmitAction,
            SessionBootstrapInfo,
        },
        members_panel::{
            render_member_action_popover, MemberActionPopoverState, ModerationActionKind,
        },
        participant_mixer::{
            can_open_participant_mixer, reconcile_participant_mixer_popover,
            render_participant_volume_mixer_popover, ParticipantMixerPopoverState,
        },
        search_and_pins::{
            render_pinned_messages_popover, PinnedPopoverState, JUMP_HIGHLIGHT_DURATION,
        },
        soundboard_panel::{
            sanitize_stem_to_shortcode, ActivePadFlash, SoundboardPanelState, StagedSoundboardAudio,
        },
        stream_popout::{
            format_popout_window_title, resolve_always_on_top_support,
            should_show_popout_placeholder, StreamPopoutView, WindowAlwaysOnTopFn,
            POPOUT_DEFAULT_HEIGHT, POPOUT_DEFAULT_WIDTH, POPOUT_MIN_HEIGHT, POPOUT_MIN_WIDTH,
            POPOUT_WINDOW_APP_ID,
        },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveModal {
    Settings,
    QuickJump,
    Verification,
    PackManager,
    DualGpuSetup,
    RoomManager,
    DirectMessage,
    CreateSpace,
    SpaceInvite,
    SpaceSettings,
    RoomSettings,
}

const TYPING_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const TYPING_IDLE_TIMEOUT: Duration = Duration::from_secs(4);

/// Returns `true` when the main composer should dispatch an outbound `SetTyping { typing: true }`
/// heartbeat for `active_room_id`.
#[inline]
pub fn should_send_typing_heartbeat(
    currently_typing_room: Option<&str>,
    active_room_id: &str,
    last_sent_elapsed: Option<Duration>,
    heartbeat_interval: Duration,
) -> bool {
    if active_room_id.trim().is_empty() {
        return false;
    }
    if currently_typing_room != Some(active_room_id) {
        return true;
    }
    last_sent_elapsed.is_none_or(|elapsed| elapsed >= heartbeat_interval)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct AutocompleteState {
    pub selected_idx: usize,
    pub dismissed_trigger: Option<(usize, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttachmentDownloadStatus {
    Downloading,
    Saved(String),
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveAudioPlaybackState {
    pub room_id: String,
    pub event_id: String,
    pub is_playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
}

/// Pure UI state tracking whether the local screenshare preview is attached, actively watched,
/// and whether its monochrome right-click context menu is open.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalPreviewUiState {
    pub attached: bool,
    pub watching: bool,
    pub context_menu_pos: Option<(f32, f32)>,
    pub last_dispatched_enabled: Option<bool>,
}

impl Default for LocalPreviewUiState {
    fn default() -> Self {
        Self {
            attached: false,
            watching: true,
            context_menu_pos: None,
            last_dispatched_enabled: None,
        }
    }
}

impl LocalPreviewUiState {
    pub fn on_attached(&mut self) {
        self.attached = true;
        self.watching = true;
        self.context_menu_pos = None;
    }

    pub fn on_detached(&mut self) {
        self.attached = false;
        self.context_menu_pos = None;
    }

    pub fn set_watching(&mut self, watching: bool) {
        self.watching = watching;
        self.context_menu_pos = None;
    }

    pub fn toggle_watching(&mut self) -> bool {
        let next = !self.watching;
        self.set_watching(next);
        next
    }

    pub fn open_context_menu(&mut self, x: f32, y: f32) {
        self.context_menu_pos = Some((x, y));
    }

    pub fn close_context_menu(&mut self) -> bool {
        self.context_menu_pos.take().is_some()
    }

    #[inline]
    pub const fn effective_backend_enabled(
        &self,
        active_stream_is_local: bool,
        call_stage_visible: bool,
    ) -> bool {
        self.attached && self.watching && active_stream_is_local && call_stage_visible
    }
}

/// Transient state for the sharp monochrome right-click context menu on sidebar rooms and DMs.
#[derive(Debug, Clone, PartialEq)]
pub struct SidebarRoomContextMenuState {
    pub room_id: String,
    pub room_label: String,
    pub is_direct: bool,
    pub pos: (f32, f32),
    pub confirm_leave: bool,
}

impl SidebarRoomContextMenuState {
    pub fn open(
        room_id: String,
        room_label: String,
        is_direct: bool,
        x: f32,
        y: f32,
    ) -> Option<Self> {
        let trimmed = room_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(Self {
            room_id: trimmed.to_owned(),
            room_label,
            is_direct,
            pos: (x, y),
            confirm_leave: false,
        })
    }

    pub fn request_leave_confirmation(&mut self) {
        self.confirm_leave = true;
    }

    pub fn cancel_leave_confirmation(&mut self) {
        self.confirm_leave = false;
    }

    pub fn confirm_leave_command(&mut self) -> Option<CoreCommand> {
        if !self.confirm_leave || self.room_id.trim().is_empty() {
            return None;
        }
        self.confirm_leave = false;
        Some(CoreCommand::LeaveRoom {
            room_id: self.room_id.clone(),
        })
    }
}

/// Transient state for the `[...]` Room Actions popover anchored to the active room header.
#[derive(Debug, Clone, PartialEq)]
pub struct RoomHeaderActionsMenuState {
    pub room_id: String,
    pub room_label: String,
    pub is_direct: bool,
    pub anchor_pos: (f32, f32),
    pub confirm_leave: bool,
}

impl RoomHeaderActionsMenuState {
    pub fn open(
        room_id: String,
        room_label: String,
        is_direct: bool,
        x: f32,
        y: f32,
    ) -> Option<Self> {
        let trimmed = room_id.trim();
        if trimmed.is_empty() {
            return None;
        }
        Some(Self {
            room_id: trimmed.to_owned(),
            room_label,
            is_direct,
            anchor_pos: (x, y),
            confirm_leave: false,
        })
    }

    pub fn request_leave_confirmation(&mut self) {
        self.confirm_leave = true;
    }

    pub fn cancel_leave_confirmation(&mut self) {
        self.confirm_leave = false;
    }

    pub fn confirm_leave_command(&mut self) -> Option<CoreCommand> {
        if !self.confirm_leave || self.room_id.trim().is_empty() {
            return None;
        }
        self.confirm_leave = false;
        Some(CoreCommand::LeaveRoom {
            room_id: self.room_id.clone(),
        })
    }
}

/// Reconciles transient room header actions popover and sidebar context menu state
/// after an `AppState` snapshot update (room switch, room removal, or logout).
pub fn reconcile_room_leave_ui_state(
    room_header_actions_menu: &mut Option<RoomHeaderActionsMenuState>,
    sidebar_room_context_menu: &mut Option<SidebarRoomContextMenuState>,
    state: &AppState,
    room_changed: bool,
) {
    if !matches!(state.auth, AuthState::LoggedIn(_)) {
        *room_header_actions_menu = None;
        *sidebar_room_context_menu = None;
        return;
    }

    if room_changed {
        *room_header_actions_menu = None;
    } else if let Some(menu) = room_header_actions_menu.as_ref() {
        let active_matches = state.active_room_id == menu.room_id;
        let room_present = state
            .rooms
            .iter()
            .any(|r| r.id == menu.room_id && !r.is_invited);
        if !active_matches || !room_present {
            *room_header_actions_menu = None;
        }
    }

    if let Some(menu) = sidebar_room_context_menu.as_ref() {
        let room_present = state
            .rooms
            .iter()
            .any(|r| r.id == menu.room_id && !r.is_invited);
        if !room_present {
            *sidebar_room_context_menu = None;
        }
    }
}

/// Transient state for the Voice Connection Details popover anchored above `VOICE CONNECTED`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VoiceDetailsPopoverState {
    pub anchor_pos: (f32, f32),
}

/// Pure state transition when toggling the Members panel against an optional open Thread root
/// and Search drawer. Returns the `CoreCommand`s to dispatch (`SelectThread(None)` and/or `FetchRoomMembers`).
pub fn transition_toggle_members_panel(
    members_panel_open: &mut bool,
    search_panel_open: &mut bool,
    members_invite_open: &mut bool,
    members_invite_error: &mut Option<String>,
    member_action_popover: &mut Option<MemberActionPopoverState>,
    active_room_id: &str,
    active_thread_root_id: Option<&str>,
) -> Vec<CoreCommand> {
    if active_room_id.trim().is_empty() {
        return Vec::new();
    }
    if *members_panel_open {
        *members_panel_open = false;
        *members_invite_open = false;
        *members_invite_error = None;
        *member_action_popover = None;
        return Vec::new();
    }
    *members_panel_open = true;
    *search_panel_open = false;
    let mut cmds = Vec::new();
    if active_thread_root_id.is_some() {
        cmds.push(CoreCommand::SelectThread(None));
    }
    cmds.push(CoreCommand::FetchRoomMembers {
        room_id: active_room_id.to_owned(),
    });
    cmds
}

/// Pure state transition when toggling the In-Room Search drawer against Members and Thread.
pub fn transition_toggle_search_panel(
    search_panel_open: &mut bool,
    members_panel_open: &mut bool,
    members_invite_open: &mut bool,
    members_invite_error: &mut Option<String>,
    member_action_popover: &mut Option<MemberActionPopoverState>,
    active_room_id: &str,
    active_thread_root_id: Option<&str>,
) -> Vec<CoreCommand> {
    if active_room_id.trim().is_empty() {
        return Vec::new();
    }
    if *search_panel_open {
        *search_panel_open = false;
        return Vec::new();
    }
    *search_panel_open = true;
    *members_panel_open = false;
    *members_invite_open = false;
    *members_invite_error = None;
    *member_action_popover = None;
    if active_thread_root_id.is_some() {
        vec![CoreCommand::SelectThread(None)]
    } else {
        Vec::new()
    }
}

/// Pure state transition when opening a Thread: closes the Members panel, Search drawer, and transient overlays.
pub fn transition_open_thread_closes_members(
    members_panel_open: &mut bool,
    search_panel_open: &mut bool,
    members_invite_open: &mut bool,
    members_invite_error: &mut Option<String>,
    member_action_popover: &mut Option<MemberActionPopoverState>,
) {
    *members_panel_open = false;
    *search_panel_open = false;
    *members_invite_open = false;
    *members_invite_error = None;
    *member_action_popover = None;
}

/// Returns `true` when the timed jump-to-event highlight generation still matches.
#[inline]
pub const fn should_clear_highlight_for_generation(
    current_generation: u64,
    scheduled_generation: u64,
) -> bool {
    current_generation == scheduled_generation
}

/// Returns `Some(room_id)` when switching to a joined room should lazily fetch pinned messages.
pub fn should_lazy_fetch_pinned_on_room_switch(
    state: &AppState,
    room_changed: bool,
) -> Option<String> {
    if !room_changed {
        return None;
    }
    let room = state.active_room()?;
    if room.is_invited || room.id.trim().is_empty() {
        return None;
    }
    if state.room_pinned_for(&room.id).is_some() {
        return None;
    }
    if state.loading_pinned_room_id.as_deref() == Some(room.id.as_str()) {
        return None;
    }
    Some(room.id.clone())
}

/// Returns `true` when switching rooms should immediately dispatch `FetchRoomMembers`.
#[inline]
pub fn should_refetch_members_on_room_switch(
    room_changed: bool,
    members_panel_open: bool,
    next_room_id: &str,
) -> bool {
    room_changed && members_panel_open && !next_room_id.trim().is_empty()
}

/// Returns `true` when screenshare transitions from inactive (`false`) to active (`true`)
/// and the Encoder Rack / Encoder panel is currently open so it should auto-close.
pub const fn should_auto_close_encoder_rack_on_screenshare_start(
    was_sharing: bool,
    is_sharing: bool,
    encoder_rack_open: bool,
) -> bool {
    !was_sharing && is_sharing && encoder_rack_open
}

/// Returns `true` when `active_screenshare` is `None` and any local preview stream state or
/// `VideoViewport` texture remains attached/retained and must be cleared immediately.
pub const fn should_clear_local_preview_on_rtc_state(
    active_screenshare_present: bool,
    active_stream_is_local: bool,
    viewport_stream_is_local: bool,
    has_available_local_stream: bool,
    local_preview_attached: bool,
) -> bool {
    !active_screenshare_present
        && (active_stream_is_local
            || viewport_stream_is_local
            || has_available_local_stream
            || local_preview_attached)
}

pub struct SpaceHeaderActionsMenuState {
    pub space_id: String,
    pub space_name: String,
    pub anchor_pos: (f32, f32),
}

/// Snapshot of modal/popover/editing state used to resolve single-step `Esc` priority.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EscapeContext {
    pub lightbox_open: bool,
    pub voice_note_recording_active: bool,
    pub sidebar_room_context_menu_open: bool,
    pub room_header_actions_menu_open: bool,
    pub space_header_actions_menu_open: bool,
    pub voice_details_popover_open: bool,
    pub participant_mixer_popover_open: bool,
    pub preview_context_menu_open: bool,
    pub remote_stream_context_menu_open: bool,
    pub member_moderation_confirm_open: bool,
    pub member_action_popover_open: bool,
    pub pinned_popover_open: bool,
    pub user_profile_open: bool,
    pub account_device_revoke_confirm_open: bool,
    pub has_modal: bool,
    pub encoder_rack_open: bool,
    pub stage_fullscreen: bool,
    pub emoji_picker_open: bool,
    pub reaction_picker_open: bool,
    pub autocomplete_open: bool,
    pub inline_edit_open: bool,
    pub pending_redact_open: bool,
    pub reply_target_open: bool,
    pub members_invite_bar_open: bool,
    pub thread_drawer_open: bool,
    pub members_panel_open: bool,
    pub search_panel_open: bool,
}

/// Ordered action returned by [`resolve_escape_action`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EscapeAction {
    CloseLightbox,
    CancelVoiceNoteRecording,
    CloseSidebarRoomContextMenu,
    CloseRoomHeaderActionsMenu,
    CloseSpaceHeaderActionsMenu,
    CloseVoiceDetailsPopover,
    CloseParticipantMixerPopover,
    ClosePreviewContextMenu,
    CloseRemoteStreamContextMenu,
    CancelMemberModeration,
    CloseMemberActionPopover,
    ClosePinnedPopover,
    CloseUserProfile,
    CancelAccountDeviceRevoke,
    CloseModal,
    CollapseCallRack,
    ExitStageFullscreen,
    CloseEmojiPicker,
    CloseReactionPicker,
    DismissAutocomplete,
    CancelInlineEdit,
    CancelPendingRedact,
    ClearReplyTarget,
    CloseMembersInviteBar,
    CloseThreadDrawer,
    CloseMembersPanel,
    CloseSearchPanel,
}

/// Resolves the highest-priority single Escape action for the current UI state.
pub const fn resolve_escape_action(ctx: &EscapeContext) -> Option<EscapeAction> {
    if ctx.lightbox_open {
        Some(EscapeAction::CloseLightbox)
    } else if ctx.voice_note_recording_active {
        Some(EscapeAction::CancelVoiceNoteRecording)
    } else if ctx.sidebar_room_context_menu_open {
        Some(EscapeAction::CloseSidebarRoomContextMenu)
    } else if ctx.room_header_actions_menu_open {
        Some(EscapeAction::CloseRoomHeaderActionsMenu)
    } else if ctx.space_header_actions_menu_open {
        Some(EscapeAction::CloseSpaceHeaderActionsMenu)
    } else if ctx.voice_details_popover_open {
        Some(EscapeAction::CloseVoiceDetailsPopover)
    } else if ctx.participant_mixer_popover_open {
        Some(EscapeAction::CloseParticipantMixerPopover)
    } else if ctx.preview_context_menu_open {
        Some(EscapeAction::ClosePreviewContextMenu)
    } else if ctx.remote_stream_context_menu_open {
        Some(EscapeAction::CloseRemoteStreamContextMenu)
    } else if ctx.member_moderation_confirm_open {
        Some(EscapeAction::CancelMemberModeration)
    } else if ctx.member_action_popover_open {
        Some(EscapeAction::CloseMemberActionPopover)
    } else if ctx.pinned_popover_open {
        Some(EscapeAction::ClosePinnedPopover)
    } else if ctx.user_profile_open {
        Some(EscapeAction::CloseUserProfile)
    } else if ctx.account_device_revoke_confirm_open {
        Some(EscapeAction::CancelAccountDeviceRevoke)
    } else if ctx.has_modal {
        Some(EscapeAction::CloseModal)
    } else if ctx.encoder_rack_open {
        Some(EscapeAction::CollapseCallRack)
    } else if ctx.stage_fullscreen {
        Some(EscapeAction::ExitStageFullscreen)
    } else if ctx.emoji_picker_open {
        Some(EscapeAction::CloseEmojiPicker)
    } else if ctx.reaction_picker_open {
        Some(EscapeAction::CloseReactionPicker)
    } else if ctx.autocomplete_open {
        Some(EscapeAction::DismissAutocomplete)
    } else if ctx.inline_edit_open {
        Some(EscapeAction::CancelInlineEdit)
    } else if ctx.pending_redact_open {
        Some(EscapeAction::CancelPendingRedact)
    } else if ctx.reply_target_open {
        Some(EscapeAction::ClearReplyTarget)
    } else if ctx.members_invite_bar_open {
        Some(EscapeAction::CloseMembersInviteBar)
    } else if ctx.thread_drawer_open {
        Some(EscapeAction::CloseThreadDrawer)
    } else if ctx.members_panel_open {
        Some(EscapeAction::CloseMembersPanel)
    } else if ctx.search_panel_open {
        Some(EscapeAction::CloseSearchPanel)
    } else {
        None
    }
}

/// Computes the bottom pixel offset for the floating loading toast so it always sits safely
/// above the bottom message composer (and optional reply banner) or Layout B call control strip.
pub const fn compute_loading_toast_bottom_offset(
    has_active_room: bool,
    has_reply_banner: bool,
    layout: LayoutMode,
    right_drawer_open: bool,
) -> f32 {
    let composer_visible =
        has_active_room && (!matches!(layout, LayoutMode::LayoutB) || right_drawer_open);
    if composer_visible {
        if has_reply_banner {
            spacing::COMPOSER_MIN_HEIGHT + spacing::SPACE_8 + spacing::SPACE_6
        } else {
            spacing::COMPOSER_MIN_HEIGHT + spacing::SPACE_6
        }
    } else if matches!(layout, LayoutMode::LayoutB) {
        spacing::CALL_CONTROL_BAR_HEIGHT + spacing::SPACE_6
    } else {
        spacing::SPACE_4
    }
}

/// Auto-dismiss deadline for interactive bottom-right audio device change toasts.
pub const AUDIO_DEVICE_TOAST_TIMEOUT: Duration = Duration::from_secs(12);

/// Semantic actions surfaced by [`UiAudioDeviceNotice`] toast buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioDeviceToastAction {
    Primary,
    Secondary,
}

/// Pure UI state for the interactive bottom-right audio device change toast.
///
/// Tracks a monotonic generation counter so stale 12 s auto-dismiss timers never clear a newer
/// notification or re-fire after an explicit button click.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AudioDeviceToastState {
    pub notice: Option<crate::rtc_bridge::UiAudioDeviceNotice>,
    pub generation: u64,
}

impl AudioDeviceToastState {
    pub fn show(&mut self, notice: crate::rtc_bridge::UiAudioDeviceNotice) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.notice = Some(notice);
        self.generation
    }

    pub fn dismiss(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.notice = None;
    }

    pub fn expire_if_generation(&mut self, generation: u64) -> bool {
        if self.generation == generation && self.notice.is_some() {
            self.notice = None;
            true
        } else {
            false
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceToastCopy {
    pub message: String,
    pub primary_label: &'static str,
    pub secondary_label: &'static str,
}

/// Formats the message and button labels for each [`UiAudioDeviceNotice`] variant.
pub fn audio_device_toast_copy(
    notice: &crate::rtc_bridge::UiAudioDeviceNotice,
) -> AudioDeviceToastCopy {
    use crate::rtc_bridge::UiAudioDeviceNotice;
    match notice {
        UiAudioDeviceNotice::AutoSwitched {
            direction,
            new_device,
            ..
        } => AudioDeviceToastCopy {
            message: format!("{} switched to {new_device}", direction.label()),
            primary_label: "Keep",
            secondary_label: "Revert",
        },
        UiAudioDeviceNotice::DefaultChangedPrompt {
            direction,
            new_device,
        } => AudioDeviceToastCopy {
            message: format!(
                "Default {} changed to {new_device}",
                direction.lower_label()
            ),
            primary_label: "Switch",
            secondary_label: "Keep",
        },
        UiAudioDeviceNotice::Fallback {
            direction,
            fallback_device,
            missing_device,
        } => AudioDeviceToastCopy {
            message: format!(
                "{} '{missing_device}' unavailable; using {fallback_device}",
                direction.label()
            ),
            primary_label: "OK",
            secondary_label: "Audio Settings",
        },
        UiAudioDeviceNotice::PinnedReturned {
            direction,
            device_name,
        } => AudioDeviceToastCopy {
            message: format!("{} '{device_name}' is available again", direction.label()),
            primary_label: "Switch back",
            secondary_label: "Keep",
        },
    }
}

/// Outcome of clicking a button on the bottom-right audio device toast.
#[derive(Debug, Clone, PartialEq)]
pub enum AudioDeviceToastEffect {
    DismissOnly,
    Dispatch(RtcViewCommand),
    OpenAudioSettings,
}

/// Pure reducer mapping a toast button click into its side effect without mutating GPUI state.
pub fn resolve_audio_device_toast_effect(
    notice: &crate::rtc_bridge::UiAudioDeviceNotice,
    action: AudioDeviceToastAction,
) -> AudioDeviceToastEffect {
    use crate::rtc_bridge::{UiAudioDeviceDirection, UiAudioDeviceNotice};
    let set_cmd = |direction: UiAudioDeviceDirection, target: Option<String>| match direction {
        UiAudioDeviceDirection::Input => RtcViewCommand::SetAudioInputDevice(target),
        UiAudioDeviceDirection::Output => RtcViewCommand::SetAudioOutputDevice(target),
    };
    match (notice, action) {
        (UiAudioDeviceNotice::AutoSwitched { .. }, AudioDeviceToastAction::Primary) => {
            AudioDeviceToastEffect::DismissOnly
        }
        (
            UiAudioDeviceNotice::AutoSwitched {
                direction,
                previous_device,
                ..
            },
            AudioDeviceToastAction::Secondary,
        ) => {
            if let Some(prev) = previous_device
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                AudioDeviceToastEffect::Dispatch(set_cmd(*direction, Some(prev.to_owned())))
            } else {
                AudioDeviceToastEffect::DismissOnly
            }
        }
        (
            UiAudioDeviceNotice::DefaultChangedPrompt {
                direction,
                new_device,
            },
            AudioDeviceToastAction::Primary,
        ) => AudioDeviceToastEffect::Dispatch(set_cmd(*direction, Some(new_device.clone()))),
        (UiAudioDeviceNotice::DefaultChangedPrompt { .. }, AudioDeviceToastAction::Secondary) => {
            AudioDeviceToastEffect::DismissOnly
        }
        (UiAudioDeviceNotice::Fallback { .. }, AudioDeviceToastAction::Primary) => {
            AudioDeviceToastEffect::DismissOnly
        }
        (UiAudioDeviceNotice::Fallback { .. }, AudioDeviceToastAction::Secondary) => {
            AudioDeviceToastEffect::OpenAudioSettings
        }
        (
            UiAudioDeviceNotice::PinnedReturned {
                direction,
                device_name,
            },
            AudioDeviceToastAction::Primary,
        ) => AudioDeviceToastEffect::Dispatch(set_cmd(*direction, Some(device_name.clone()))),
        (UiAudioDeviceNotice::PinnedReturned { .. }, AudioDeviceToastAction::Secondary) => {
            AudioDeviceToastEffect::DismissOnly
        }
    }
}

/// Pure UI state for the dismissible floating error toast.
///
/// Hides a dismissed error immediately on `×`, keeps it hidden while `state.last_error` still
/// holds that same string, resets when `last_error` clears to `None` (e.g. on room/space switch),
/// and re-triggers automatically when a new distinct error string arrives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ErrorToastState {
    pub dismissed_error: Option<String>,
}

impl ErrorToastState {
    pub fn sync_with_last_error(&mut self, last_error: Option<&str>) {
        match last_error {
            None => self.dismissed_error = None,
            Some(err) if self.dismissed_error.as_deref() != Some(err) => {
                self.dismissed_error = None;
            }
            Some(_) => {}
        }
    }

    pub fn dismiss(&mut self, err: &str) {
        self.dismissed_error = Some(err.to_owned());
    }

    pub fn active_error(&self, last_error: Option<&str>) -> Option<String> {
        let err = last_error?;
        if self.dismissed_error.as_deref() == Some(err) {
            None
        } else {
            Some(err.to_owned())
        }
    }
}

fn active_modal_inline_error(
    active_modal: Option<ActiveModal>,
    settings_tab: SettingsTab,
    state: &AppState,
) -> Option<&str> {
    match active_modal {
        Some(ActiveModal::Settings) if settings_tab == SettingsTab::Security => {
            state.recovery_status.last_error.as_deref()
        }
        Some(ActiveModal::SpaceSettings) => state
            .space_settings
            .as_ref()
            .and_then(|snap| snap.last_error.as_deref()),
        Some(ActiveModal::PackManager) => state.last_error.as_deref(),
        _ => None,
    }
}

fn resolve_floating_error_toast(
    is_logged_in: bool,
    active_modal: Option<ActiveModal>,
    settings_tab: SettingsTab,
    state: &AppState,
    error_toast: &ErrorToastState,
    desktop_error_notice: Option<&str>,
) -> Option<String> {
    if !is_logged_in {
        return None;
    }
    let candidate = error_toast
        .active_error(state.last_error.as_deref())
        .or_else(|| desktop_error_notice.map(str::to_owned))?;
    if active_modal_inline_error(active_modal, settings_tab, state)
        .is_some_and(|inline| inline.trim() == candidate.trim())
    {
        return None;
    }
    Some(candidate)
}

/// Priority-ordered top notice slot variants (at most one bar is rendered at a time).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TopBannerKind {
    IncomingCall,
    Verification,
    E2eeRecovery,
    UpdateAvailable,
}

/// Selected single top notice bar and count of suppressed lower-priority notices.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActiveTopBannerSelection {
    pub active: TopBannerKind,
    pub additional_pending: usize,
}

/// Selects at most ONE active top banner in strict priority order:
/// `IncomingCall` > `Verification` > `E2eeRecovery` > `UpdateAvailable`.
///
/// When `in_stage_fullscreen` is `true`, non-call notices are suppressed while an incoming call
/// banner remains visible.
pub const fn select_active_top_banner(
    has_incoming_call: bool,
    has_verification: bool,
    has_e2ee_recovery: bool,
    has_update_available: bool,
    in_stage_fullscreen: bool,
) -> Option<ActiveTopBannerSelection> {
    let show_ver = has_verification && !in_stage_fullscreen;
    let show_rec = has_e2ee_recovery && !in_stage_fullscreen;
    let show_upd = has_update_available && !in_stage_fullscreen;

    let total = (has_incoming_call as usize)
        + (show_ver as usize)
        + (show_rec as usize)
        + (show_upd as usize);
    if total == 0 {
        return None;
    }

    let active = if has_incoming_call {
        TopBannerKind::IncomingCall
    } else if show_ver {
        TopBannerKind::Verification
    } else if show_rec {
        TopBannerKind::E2eeRecovery
    } else {
        TopBannerKind::UpdateAvailable
    };

    Some(ActiveTopBannerSelection {
        active,
        additional_pending: total - 1,
    })
}

/// Live state of an in-app signed update download and verification workflow.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum UpdateDownloadStage {
    #[default]
    Idle,
    FetchingManifest,
    Downloading {
        asset_name: String,
        downloaded_bytes: u64,
        total_bytes: Option<u64>,
        bytes_per_sec: Option<u64>,
        eta_secs: Option<u64>,
    },
    VerifyingSignature,
    VerifyingChecksum,
    ReadyToApply {
        asset_name: String,
        verified_sha256_prefix: String,
        action_label: String,
    },
    Applying,
    Failed {
        message: String,
    },
}

/// Update status snapshot pushed from `ratrix`'s background updater into `ratrix-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpdateUiStatus {
    pub current_version: String,
    pub install_method_label: String,
    pub update_command: String,
    pub auto_check_updates: bool,
    pub checking: bool,
    pub available_version: Option<String>,
    pub release_url: Option<String>,
    pub last_check_error: Option<String>,
    pub supports_in_app_download: bool,
    pub download_stage: UpdateDownloadStage,
}

impl Default for UpdateUiStatus {
    fn default() -> Self {
        Self {
            current_version: env!("CARGO_PKG_VERSION").to_owned(),
            install_method_label: "Standalone Binary".to_owned(),
            update_command:
                "curl -fsSL https://raw.githubusercontent.com/M-K-B-Solutions/Ratrix/main/assets/linux/install.sh | bash"
                    .to_owned(),
            auto_check_updates: true,
            checking: false,
            available_version: None,
            release_url: None,
            last_check_error: None,
            supports_in_app_download: false,
            download_stage: UpdateDownloadStage::Idle,
        }
    }
}

/// Commands dispatched from `ratrix-ui` to `ratrix`'s background updater actor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateUiCommand {
    CheckNow,
    SetAutoCheck(bool),
    LaunchTerminalUpdate,
    StartInAppDownload,
    CancelInAppDownload,
    ApplyDownloadedUpdate,
}

/// Events emitted by `ratrix`'s background updater actor into `ratrix-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateUiEvent {
    StatusUpdated(Box<UpdateUiStatus>),
    TerminalLaunchResult { launched: bool, command: String },
    RequestAppQuit,
}

/// Bounded `flume` bridge between `ratrix`'s background updater and `ratrix-ui`.
#[derive(Clone)]
pub struct UpdateUiBridge {
    pub cmd_tx: flume::Sender<UpdateUiCommand>,
    pub evt_rx: flume::Receiver<UpdateUiEvent>,
}

const MIN_SAVED_WINDOW_WIDTH: f32 = 320.0;
const MIN_SAVED_WINDOW_HEIGHT: f32 = 240.0;

#[derive(Debug, Clone, Copy, PartialEq)]
struct SavedMainWindowGeometry {
    bounds: Option<Bounds<Pixels>>,
    size: (f32, f32),
    maximized: bool,
}

impl SavedMainWindowGeometry {
    fn from_default_size(width: f32, height: f32) -> Self {
        Self {
            bounds: None,
            size: (width, height),
            maximized: false,
        }
    }

    fn capture(window_bounds: WindowBounds, fallback_size: (f32, f32)) -> Self {
        let inner = window_bounds.get_bounds();
        let valid = is_valid_saved_bounds(inner);
        let size = if valid {
            (f32::from(inner.size.width), f32::from(inner.size.height))
        } else {
            fallback_size
        };
        Self {
            bounds: valid.then_some(inner),
            size,
            maximized: matches!(window_bounds, WindowBounds::Maximized(_)),
        }
    }

    fn to_window_bounds(self, cx: &App) -> WindowBounds {
        let bounds = self
            .bounds
            .unwrap_or_else(|| Bounds::centered(None, size(px(self.size.0), px(self.size.1)), cx));
        if self.maximized {
            WindowBounds::Maximized(bounds)
        } else {
            WindowBounds::Windowed(bounds)
        }
    }
}

fn is_valid_saved_bounds(bounds: Bounds<Pixels>) -> bool {
    let w = f32::from(bounds.size.width);
    let h = f32::from(bounds.size.height);
    let x = f32::from(bounds.origin.x);
    let y = f32::from(bounds.origin.y);
    w.is_finite()
        && h.is_finite()
        && x.is_finite()
        && y.is_finite()
        && w >= MIN_SAVED_WINDOW_WIDTH
        && h >= MIN_SAVED_WINDOW_HEIGHT
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShowWindowAction {
    OpenNew,
    ActivateExisting,
    NoopAlreadyFocused,
}

#[inline]
const fn resolve_show_window_action(
    main_window_exists: bool,
    is_visible: bool,
    is_focused: bool,
) -> ShowWindowAction {
    if !main_window_exists {
        ShowWindowAction::OpenNew
    } else if is_visible && is_focused {
        ShowWindowAction::NoopAlreadyFocused
    } else {
        ShowWindowAction::ActivateExisting
    }
}

#[inline]
const fn should_close_popout_on_main_window_close(action: WindowCloseAction) -> bool {
    matches!(action, WindowCloseAction::Quit)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopoutDockBackAction {
    DockIntoExistingMain,
    ReopenMainWindow,
}

#[inline]
const fn resolve_popout_dock_back_action(main_window_updated: bool) -> PopoutDockBackAction {
    if main_window_updated {
        PopoutDockBackAction::DockIntoExistingMain
    } else {
        PopoutDockBackAction::ReopenMainWindow
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopoutStopWatchingAction {
    HandledByMain,
    UnsubscribeDirectlyAndClearStaleMain,
}

#[inline]
const fn resolve_popout_stop_watching_action(
    main_window_updated: bool,
) -> PopoutStopWatchingAction {
    if main_window_updated {
        PopoutStopWatchingAction::HandledByMain
    } else {
        PopoutStopWatchingAction::UnsubscribeDirectlyAndClearStaleMain
    }
}

fn select_initial_active_video_stream(
    initial_video_streams: &BTreeMap<(String, String), UiVideoFrameReceiver>,
    preferred: Option<&(String, String)>,
    popped_out: Option<&(String, String)>,
) -> Option<(String, String)> {
    if let Some(pref) = preferred {
        if initial_video_streams.contains_key(pref) {
            return Some(pref.clone());
        }
    }
    if let Some(popped) = popped_out {
        if initial_video_streams.contains_key(popped) {
            return Some(popped.clone());
        }
    }
    initial_video_streams
        .keys()
        .find(|k| !is_local_preview_stream_key(k))
        .or_else(|| initial_video_streams.keys().next())
        .cloned()
}

fn should_mount_initial_main_viewport(
    stage_visible: bool,
    active_video_stream: Option<&(String, String)>,
    popped_out_stream_key: Option<&(String, String)>,
) -> bool {
    if !stage_visible {
        return false;
    }
    let Some(key) = active_video_stream else {
        return false;
    };
    !is_local_preview_stream_key(key)
        && !should_show_popout_placeholder(Some(key), popped_out_stream_key)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PopoutCloseDisposition {
    NotPopout,
    Internal,
    DockBackIntoMain { key: Option<(String, String)> },
    StopWatchingOrphaned { key: Option<(String, String)> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct WindowClosedPlan {
    clear_active_window: bool,
    clear_popout_window: bool,
    clear_popped_out_stream_key: bool,
    close_popout_for_quit: bool,
    popout_disposition: PopoutCloseDisposition,
    publish_tray_hidden: bool,
    wipe_private_ram_cache: bool,
    quit_app: bool,
}

#[allow(clippy::too_many_arguments)]
fn resolve_window_closed_by_id(
    closed_window_id: WindowId,
    active_window_id: Option<WindowId>,
    popout_window_id: Option<WindowId>,
    popped_out_stream_key: Option<(String, String)>,
    internally_closing_popouts: &mut HashSet<WindowId>,
    opening_main_window: bool,
    minimize_to_tray_on_close: bool,
    tray_available: bool,
    quitting: bool,
) -> WindowClosedPlan {
    let keep_alive =
        should_keep_alive_on_window_close(minimize_to_tray_on_close, tray_available, quitting);

    if active_window_id == Some(closed_window_id) {
        return WindowClosedPlan {
            clear_active_window: true,
            clear_popout_window: false,
            clear_popped_out_stream_key: false,
            close_popout_for_quit: !keep_alive && popout_window_id.is_some(),
            popout_disposition: PopoutCloseDisposition::NotPopout,
            publish_tray_hidden: keep_alive,
            wipe_private_ram_cache: keep_alive,
            quit_app: !keep_alive,
        };
    }

    let is_internal_popout = internally_closing_popouts.remove(&closed_window_id);
    let matches_popout = popout_window_id == Some(closed_window_id);
    if is_internal_popout || matches_popout {
        let clear_popout_window = matches_popout;
        let popout_still_open = popout_window_id.is_some() && !clear_popout_window;
        let main_still_open = active_window_id.is_some() || opening_main_window;
        let zero_windows_left = !main_still_open && !popout_still_open;

        let (clear_popped_out_stream_key, popout_disposition) = if is_internal_popout {
            (false, PopoutCloseDisposition::Internal)
        } else if active_window_id.is_some() {
            (
                true,
                PopoutCloseDisposition::DockBackIntoMain {
                    key: popped_out_stream_key,
                },
            )
        } else {
            (
                true,
                PopoutCloseDisposition::StopWatchingOrphaned {
                    key: popped_out_stream_key,
                },
            )
        };

        return WindowClosedPlan {
            clear_active_window: false,
            clear_popout_window,
            clear_popped_out_stream_key,
            close_popout_for_quit: false,
            popout_disposition,
            publish_tray_hidden: zero_windows_left && keep_alive,
            wipe_private_ram_cache: false,
            quit_app: zero_windows_left && !keep_alive,
        };
    }

    let zero_windows_left =
        active_window_id.is_none() && popout_window_id.is_none() && !opening_main_window;
    WindowClosedPlan {
        clear_active_window: false,
        clear_popout_window: false,
        clear_popped_out_stream_key: false,
        close_popout_for_quit: false,
        popout_disposition: PopoutCloseDisposition::NotPopout,
        publish_tray_hidden: zero_windows_left && keep_alive,
        wipe_private_ram_cache: false,
        quit_app: zero_windows_left && !keep_alive,
    }
}

struct ForegroundCoordinator {
    latest_state: Arc<AppState>,
    latest_rtc_state: Arc<UiRtcState>,
    /// Newest telemetry sample since `latest_rtc_state`; merged in only when a window opens.
    latest_telemetry: Option<crate::rtc_bridge::UiCallTelemetry>,
    latest_mic_meter: UiMicMeter,
    screenshare_audio_warning: ScreenshareAudioWarningState,
    attached_video_streams: BTreeMap<(String, String), UiVideoFrameReceiver>,
    outgoing_ringing_room_id: Option<String>,
    active_ringtone: Option<RingtoneKind>,
    active_window: Option<WindowHandle<RatrixShell>>,
    main_window_visible: bool,
    popout_window: Option<WindowHandle<StreamPopoutView>>,
    popped_out_stream_key: Option<(String, String)>,
    preferred_active_video_stream: Option<(String, String)>,
    internally_closing_popouts: HashSet<WindowId>,
    always_on_top_fn: Option<WindowAlwaysOnTopFn>,
    activation_token_sink: Option<ActivationTokenSinkFn>,
    perf_state_emitter: PerfStateEmitter,
    stage_fullscreen: bool,
    opening_window: bool,
    saved_window_geometry: SavedMainWindowGeometry,
    initial_settings_tab: Option<SettingsTab>,
    initial_telemetry_hud_expanded: bool,
    diagnostic_log_path: Option<PathBuf>,
    quitting: bool,
    quit_dispatched: bool,
    ui_bridge: UiBridge,
    desktop_bridge: DesktopBridge,
    rtc_bridge: RtcViewBridge,
    session_bootstrap: SessionBootstrapInfo,
    update_status: UpdateUiStatus,
    update_bridge: Option<UpdateUiBridge>,
    /// Main-thread tray (Windows) or forwarding stub (Linux); dropped on the foreground thread.
    tray: ForegroundTraySlot,
    /// Aggregates per-stream visibility and quantized (64 px) rendered dimensions across main
    /// `VideoViewport` and `StreamPopoutView` with a 300 ms debounce before notifying LiveKit.
    viewport_aggregator: RemoteViewportAggregator,
    viewport_debounce_generation: u64,
    viewport_debounce_task: Option<gpui::Task<()>>,
}

/// Optional window dimensions and initial presentation overrides for [`run_app_with_options`].
#[derive(Clone)]
pub struct ShellLaunchOptions {
    pub window_width: f32,
    pub window_height: f32,
    pub initial_settings_tab: Option<SettingsTab>,
    pub initial_telemetry_hud_expanded: bool,
    pub initial_mic_meter: UiMicMeter,
    pub initial_video_streams: BTreeMap<(String, String), UiVideoFrameReceiver>,
    pub diagnostic_log_path: Option<PathBuf>,
    pub window_always_on_top_fn: Option<WindowAlwaysOnTopFn>,
    pub activation_token_sink: Option<ActivationTokenSinkFn>,
    pub perf_state_sink: Option<PerfStateSinkFn>,
}

impl Default for ShellLaunchOptions {
    fn default() -> Self {
        Self {
            window_width: 1280.0,
            window_height: 800.0,
            initial_settings_tab: None,
            initial_telemetry_hud_expanded: false,
            initial_mic_meter: UiMicMeter::default(),
            initial_video_streams: BTreeMap::new(),
            diagnostic_log_path: None,
            window_always_on_top_fn: None,
            activation_token_sink: None,
            perf_state_sink: None,
        }
    }
}

impl ForegroundCoordinator {
    #[inline]
    fn can_hide_to_tray(&self) -> bool {
        self.latest_state.system.minimize_to_tray_on_close && self.desktop_bridge.tray_available
    }

    fn publish_tray_state(&mut self) {
        let update = build_tray_update(
            &self.latest_state,
            self.main_window_visible,
            self.can_hide_to_tray(),
        );
        self.tray.publish(update, &self.desktop_bridge);
    }

    fn stage_activation_token(&self, token: Option<String>) {
        if let Some(sink) = &self.activation_token_sink {
            sink(token);
        }
    }

    fn maybe_emit_perf_state(&mut self) {
        if !self.perf_state_emitter.is_enabled() {
            return;
        }
        let active_room_encrypted = self
            .latest_rtc_state
            .active_room_id
            .as_deref()
            .and_then(|room_id| {
                self.latest_state
                    .rooms
                    .iter()
                    .find(|room| room.id == room_id)
            })
            .is_some_and(|room| room.is_encrypted);
        let remote_video_attached_count = self
            .attached_video_streams
            .keys()
            .filter(|k| !is_local_preview_stream_key(k))
            .count();
        let auth = &self.latest_state.auth;
        let sync = self.latest_state.sync;
        let rtc = &self.latest_rtc_state;
        let fullscreen = self.stage_fullscreen;
        let popout_active = self.popped_out_stream_key.is_some();
        let shutting_down = self.quitting;
        let _ = self.perf_state_emitter.maybe_emit(|| {
            build_perf_state_snapshot(
                auth,
                sync,
                active_room_encrypted,
                rtc,
                remote_video_attached_count,
                fullscreen,
                popout_active,
                shutting_down,
            )
        });
    }
}

impl Global for ForegroundCoordinator {}

const MAX_PRIVATE_PREVIEW_ASSETS: usize = 32;
const MAX_PRIVATE_PREVIEW_BYTES_BUDGET: usize = 16 * 1024 * 1024;
const MAX_DROPPED_ATTACHMENT_BYTES: usize = 100 * 1024 * 1024;

#[inline]
pub fn private_asset_key(room_id: &str, event_id: &str) -> String {
    format!("{room_id}\u{001F}{event_id}")
}

/// Root foreground GPUI view holding the latest shared `Arc<AppState>` snapshot and interactive inputs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ActiveResizeDrag {
    StageVertical {
        start_y_px: f32,
        start_ratio: f32,
        container_height_px: f32,
    },
    LayoutBDrawerHorizontal {
        start_x_px: f32,
        start_width_px: f32,
    },
}

/// Returns `true` when entering theater/fullscreen Call Stage is permitted.
#[inline]
pub const fn can_enter_stage_fullscreen(logged_in: bool, call_active: bool) -> bool {
    logged_in && call_active
}

/// Returns `true` when the main window is hidden or minimized and its `VideoViewport` should
/// suspend GPU uploads (any popped-out window continues rendering via its own viewport).
#[inline]
pub const fn should_suspend_main_viewport(main_window_hidden: bool) -> bool {
    main_window_hidden
}

/// Inputs determining whether automatic `m.read` receipts may fire for the active room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoReadEligibility {
    pub logged_in: bool,
    pub has_active_room: bool,
    pub main_window_hidden: bool,
    pub main_window_active: bool,
    pub viewing_stage_fullscreen: bool,
    pub layout_b_drawer_collapsed: bool,
    pub main_timeline_scrolled_up: bool,
}

/// Returns `true` only when the user is actively viewing the bottom of the active room timeline
/// with the main window visible, focused, not in fullscreen Call Stage, and not occluded by
/// Layout B's collapsed right chat drawer.
#[inline]
pub const fn can_auto_mark_room_read(ctx: AutoReadEligibility) -> bool {
    ctx.logged_in
        && ctx.has_active_room
        && !ctx.main_window_hidden
        && ctx.main_window_active
        && !ctx.viewing_stage_fullscreen
        && !ctx.layout_b_drawer_collapsed
        && !ctx.main_timeline_scrolled_up
}

/// Side effect produced when transitioning the automatic read-receipt eligibility gate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoReadTransition {
    Noop,
    Cancel,
    Schedule,
}

/// Advances `auto_read_generation` when eligibility drops from `true` to `false` (canceling any
/// in-flight 600ms debounce timer), or requests rescheduling when eligibility is restored.
#[inline]
pub const fn reconcile_auto_read_generation(
    generation: u64,
    was_eligible: bool,
    now_eligible: bool,
) -> (u64, AutoReadTransition) {
    match (was_eligible, now_eligible) {
        (true, false) => (generation.wrapping_add(1), AutoReadTransition::Cancel),
        (false, true) => (generation, AutoReadTransition::Schedule),
        _ => (generation, AutoReadTransition::Noop),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RemoteVideoAttachAction {
    AttachNow,
    DeferPoppedOut,
    DeferWindowHidden,
    DeferStageHidden,
    KeepExistingActiveStream,
}

impl RemoteVideoAttachAction {
    #[inline]
    pub(crate) const fn attached(self) -> bool {
        matches!(self, Self::AttachNow)
    }

    #[inline]
    pub(crate) const fn reason(self) -> &'static str {
        match self {
            Self::AttachNow => "attached",
            Self::DeferPoppedOut => "popped_out",
            Self::DeferWindowHidden => "window_hidden",
            Self::DeferStageHidden => "stage_not_visible",
            Self::KeepExistingActiveStream => "another_stream_active",
        }
    }
}

pub(crate) fn decide_remote_video_attach(
    key: &(String, String),
    active_video_stream: Option<&(String, String)>,
    available_video_streams: &[(String, String)],
    popped_out_stream_key: Option<&(String, String)>,
    main_window_hidden: bool,
    call_stage_visible: bool,
) -> RemoteVideoAttachAction {
    let should_focus = match active_video_stream {
        None => true,
        Some(cur) => cur == key || !available_video_streams.contains(cur),
    };
    if !should_focus {
        return RemoteVideoAttachAction::KeepExistingActiveStream;
    }
    if popped_out_stream_key == Some(key) {
        return RemoteVideoAttachAction::DeferPoppedOut;
    }
    if main_window_hidden {
        return RemoteVideoAttachAction::DeferWindowHidden;
    }
    if !call_stage_visible {
        return RemoteVideoAttachAction::DeferStageHidden;
    }
    RemoteVideoAttachAction::AttachNow
}

/// `true` when a freshly attached remote video receiver must be forwarded to the open pop-out
/// window (its stream key is popped out), so re-attach after reconnect never freezes it.
pub(crate) fn should_forward_attach_to_popout(
    key: &(String, String),
    popped_out_stream_key: Option<&(String, String)>,
    popout_window_open: bool,
) -> bool {
    popout_window_open && popped_out_stream_key == Some(key)
}

/// Returns `true` when active `stage_fullscreen` must auto-exit on logout or call disconnect.
#[inline]
pub const fn should_exit_stage_fullscreen(
    stage_fullscreen: bool,
    logged_in: bool,
    call_active: bool,
) -> bool {
    stage_fullscreen && (!logged_in || !call_active)
}

/// Pure ringtone arbiter resolving which synthesized desktop ringtone (if any) should play.
pub fn resolve_desired_ringtone(
    incoming: Option<&IncomingCallState>,
    call_active: bool,
    outgoing_ringing: bool,
    remote_peer_count: usize,
) -> Option<RingtoneKind> {
    if !call_active {
        if let Some(inc) = incoming {
            if !inc.silenced && inc.notification_type == CallNotificationType::Ring {
                return Some(RingtoneKind::Incoming);
            }
        }
        return None;
    }
    if outgoing_ringing && remote_peer_count == 0 {
        return Some(RingtoneKind::OutgoingRingback);
    }
    None
}

fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
    tray_available: bool,
    active_modal: Option<ActiveModal>,
    pub user_profile_target: Option<UserProfileTarget>,
    pub settings_tab: SettingsTab,
    pub show_raw_alsa_plugins: bool,
    focus_handle: FocusHandle,
    pub login_form: LoginFormState,
    pub verification_form: VerificationFormState,
    pub pack_manager_form: PackManagerFormState,
    pub room_modal_form: RoomModalFormState,
    pub dm_modal_form: DmModalFormState,
    pub create_space_form: CreateSpaceFormState,
    pub space_invite_form: SpaceInviteModalFormState,
    pub space_settings_form: SpaceSettingsModalState,
    pub room_settings_form: RoomSettingsModalState,
    pub account_settings_form: AccountSettingsState,
    pub emoji_picker: EmojiPickerState,
    pub encoder_rack_form: EncoderRackFormState,
    pub gpu_setup_form: GpuSetupFormState,
    pub ptt_shortcut_input: Entity<MonoTextInput>,
    pub recovery_key_input: Entity<MonoTextInput>,
    pub recovery_key_revealed: bool,
    pub recovery_reset_confirm: RecoveryResetConfirmState,
    pub inline_edit_target: Option<(String, String)>,
    pub inline_edit_input: Entity<MonoTextInput>,
    pub pending_redact_target: Option<(String, String)>,
    pub room_header_actions_menu: Option<RoomHeaderActionsMenuState>,
    pub space_header_actions_menu: Option<SpaceHeaderActionsMenuState>,
    pub sidebar_room_context_menu: Option<SidebarRoomContextMenuState>,
    pub voice_details_popover: Option<VoiceDetailsPopoverState>,
    pub participant_mixer_popover: Option<ParticipantMixerPopoverState>,
    pub members_panel_open: bool,
    pub members_invite_open: bool,
    pub members_invite_input: Entity<MonoTextInput>,
    pub members_invite_error: Option<String>,
    pub member_action_popover: Option<MemberActionPopoverState>,
    pub member_moderation_reason_input: Entity<MonoTextInput>,
    pub search_panel_open: bool,
    pub search_input: Entity<MonoTextInput>,
    pub search_jump_notice: Option<String>,
    search_debounce_generation: u64,
    pub pinned_popover: Option<PinnedPopoverState>,
    pub highlighted_event_id: Option<(String, String)>,
    pub highlight_generation: u64,
    pub reaction_picker_target: Option<(String, String)>,
    pub reaction_picker_filter: Entity<MonoTextInput>,
    pub video_viewport: Entity<VideoViewport>,
    pub active_video_stream: Option<(String, String)>,
    pub available_video_streams: Vec<(String, String)>,
    pub popped_out_stream_key: Option<(String, String)>,
    pub local_preview: LocalPreviewUiState,
    pub remote_stream_context_menu: Option<RemoteStreamContextMenuState>,
    pub main_window_hidden: bool,
    pub main_window_active: bool,
    pub call_stage_override: CallStageOverride,
    pub stage_fullscreen: bool,
    stage_fullscreen_entered_os: bool,
    fullscreen_chrome: FullscreenChromeState,
    pub stage_split_ratio: f32,
    pub layout_b_drawer_width_px: f32,
    pub active_resize_drag: Option<ActiveResizeDrag>,
    pub outgoing_ringing_room_id: Option<String>,
    active_ringtone: Option<RingtoneKind>,
    incoming_call_timer_gen: u64,
    pub encoder_rack_open: bool,
    pub telemetry_hud_expanded: bool,
    pub screenshare_audio_warning: ScreenshareAudioWarningState,
    pub soundboard_panel: SoundboardPanelState,
    pub soundboard_panel_open: bool,
    pub main_autocomplete: AutocompleteState,
    pub main_mention_autocomplete: AutocompleteState,
    pub thread_autocomplete: AutocompleteState,
    mention_members_fetched_rooms: HashSet<String>,
    avatar_members_fetched_rooms: HashSet<String>,
    local_typing_room_id: Option<String>,
    last_typing_sent_at: Option<Instant>,
    typing_idle: TypingIdleTimer,
    typing_expiry_generation: u64,
    auto_read_generation: u64,
    auto_read_last_dispatched: Option<(String, String)>,
    pub composer_input: Entity<MonoTextInput>,
    pub thread_composer_input: Entity<MonoTextInput>,
    pub staged_attachments: StagedAttachmentQueue,
    pub pending_stage_room_id: Option<String>,
    pub composer_error_notice: Option<String>,
    pub voice_note_recorder: VoiceNoteRecorderUiState,
    draft_sync: DraftSyncTracker,
    draft_debounce: DraftDebounceTimer,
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
    prev_main_room_id: String,
    prev_main_fps: Vec<TimelineRowFingerprint>,
    prev_main_has_typing_strip: bool,
    prev_thread_scope_id: String,
    prev_thread_fps: Vec<TimelineRowFingerprint>,
    last_seen_verification_flow_id: Option<String>,
    error_toast: ErrorToastState,
    audio_device_toast: AudioDeviceToastState,
    update_status: UpdateUiStatus,
    update_bridge: Option<UpdateUiBridge>,
    update_banner_dismissed_version: Option<String>,
    update_toast: Option<String>,
    pub diagnostic_log_path: Option<PathBuf>,
    next_txn_seq: u64,
    _subscriptions: Vec<Subscription>,
}

/// Returns `true` when clicking a sidebar room row should immediately trigger joining a voice call.
///
/// Requires a voice room, at least a double-click (`click_count >= 2`), a non-empty room ID,
/// and that the client is not already connecting or connected to any call.
pub fn should_join_voice_room_on_click(
    is_voice: bool,
    click_count: usize,
    call_active: bool,
    _active_call_room_id: Option<&str>,
    target_room_id: &str,
) -> bool {
    if !is_voice || click_count < 2 || target_room_id.trim().is_empty() {
        return false;
    }
    !call_active
}

impl RatrixShell {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        initial_state: Arc<AppState>,
        initial_rtc_state: Arc<UiRtcState>,
        initial_mic_meter: UiMicMeter,
        initial_video_streams: &BTreeMap<(String, String), UiVideoFrameReceiver>,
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
            cx,
        );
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
                if event.is_scrolled && event.visible_range.start == 0 {
                    let room_id = shell.state.active_room_id.clone();
                    if let Some(tl) = shell.state.room_timeline(&room_id) {
                        if tl.has_more_back && !tl.loading_back {
                            shell.dispatch(CoreCommand::PaginateBack { room_id, limit: 50 });
                        }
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

        // Create / Join Room modal field subscriptions (Tab cycling & Enter submission)
        let room_create_entities = [
            room_modal_form.room_name_input.clone(),
            room_modal_form.invites_input.clone(),
        ];
        for (idx, ent) in room_create_entities.into_iter().enumerate() {
            subscriptions.push(cx.subscribe_in(
                &ent,
                window,
                move |this, _, event: &InputEvent, window, cx| {
                    if this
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

        // New Direct Message / User Search modal input subscription
        let dm_query_ent = dm_modal_form.query_input.clone();
        subscriptions.push(cx.subscribe_in(
            &dm_query_ent,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if *event == InputEvent::Changed {
                    this.dm_modal_form.handle_query_event(event);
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
            &space_invite_form.search_input,
            window,
            |this, _, event: &InputEvent, _, cx| match event {
                InputEvent::Changed => {
                    this.space_invite_form.logic.error = None;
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
                        this.dispatch_rtc(RtcViewCommand::SetPttShortcut(trig));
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
        ) {
            if let Some(key) = active_video_stream.as_ref() {
                if let Some(rx) = initial_video_streams.get(key) {
                    video_viewport.update(cx, |vp, cx| {
                        vp.attach_stream(key.clone(), rx.clone(), Some(window), cx);
                    });
                    report_main_viewport_visibility(Some(key.clone()), true, cx);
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
            ..Default::default()
        };
        if local_preview.attached {
            local_preview.last_dispatched_enabled = Some(
                local_preview.effective_backend_enabled(
                    active_video_stream
                        .as_ref()
                        .is_some_and(is_local_preview_stream_key),
                    initial_stage_visible,
                ),
            );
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
            tray_available,
            active_modal: initial_modal,
            user_profile_target: None,
            settings_tab: SettingsTab::default(),
            show_raw_alsa_plugins: false,
            focus_handle,
            login_form,
            verification_form,
            pack_manager_form,
            room_modal_form,
            dm_modal_form,
            create_space_form,
            space_invite_form,
            space_settings_form,
            room_settings_form,
            account_settings_form,
            emoji_picker,
            encoder_rack_form,
            gpu_setup_form,
            ptt_shortcut_input,
            recovery_key_input,
            recovery_key_revealed: false,
            recovery_reset_confirm: RecoveryResetConfirmState::default(),
            inline_edit_target: None,
            inline_edit_input,
            pending_redact_target: None,
            room_header_actions_menu: None,
            space_header_actions_menu: None,
            sidebar_room_context_menu: None,
            voice_details_popover: None,
            participant_mixer_popover: None,
            members_panel_open: false,
            members_invite_open: false,
            members_invite_input,
            members_invite_error: None,
            member_action_popover: None,
            member_moderation_reason_input,
            search_panel_open: false,
            search_input,
            search_jump_notice: None,
            search_debounce_generation: 0,
            pinned_popover: None,
            highlighted_event_id: None,
            highlight_generation: 0,
            reaction_picker_target: None,
            reaction_picker_filter,
            video_viewport,
            active_video_stream,
            available_video_streams,
            popped_out_stream_key: initial_popped_out_stream_key,
            local_preview,
            remote_stream_context_menu: None,
            main_window_hidden: false,
            main_window_active,
            call_stage_override: initial_call_stage_override,
            stage_fullscreen: false,
            stage_fullscreen_entered_os: false,
            fullscreen_chrome: FullscreenChromeState::default(),
            stage_split_ratio: DEFAULT_STAGE_SPLIT_RATIO,
            layout_b_drawer_width_px: DEFAULT_LAYOUT_B_DRAWER_WIDTH_PX,
            active_resize_drag: None,
            outgoing_ringing_room_id: None,
            active_ringtone: None,
            incoming_call_timer_gen: 0,
            encoder_rack_open: false,
            telemetry_hud_expanded: false,
            screenshare_audio_warning: ScreenshareAudioWarningState::default(),
            soundboard_panel,
            soundboard_panel_open: false,
            main_autocomplete: AutocompleteState::default(),
            main_mention_autocomplete: AutocompleteState::default(),
            thread_autocomplete: AutocompleteState::default(),
            mention_members_fetched_rooms: HashSet::new(),
            avatar_members_fetched_rooms: HashSet::new(),
            local_typing_room_id: None,
            last_typing_sent_at: None,
            typing_idle: TypingIdleTimer::new(TYPING_IDLE_TIMEOUT),
            typing_expiry_generation: 0,
            auto_read_generation: 0,
            auto_read_last_dispatched: None,
            composer_input,
            thread_composer_input,
            staged_attachments: StagedAttachmentQueue::default(),
            pending_stage_room_id: None,
            composer_error_notice: None,
            voice_note_recorder: VoiceNoteRecorderUiState::default(),
            draft_sync,
            draft_debounce: DraftDebounceTimer::default(),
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
            prev_main_room_id,
            prev_main_fps: initial_main_fps,
            prev_main_has_typing_strip: false,
            prev_thread_scope_id,
            prev_thread_fps: initial_thread_fps,
            last_seen_verification_flow_id,
            error_toast: ErrorToastState::default(),
            audio_device_toast: AudioDeviceToastState::default(),
            update_status: UpdateUiStatus::default(),
            update_bridge: None,
            update_banner_dismissed_version: None,
            update_toast: None,
            diagnostic_log_path: None,
            next_txn_seq: 0,
            _subscriptions: subscriptions,
        }
    }

    #[inline]
    pub fn state(&self) -> &AppState {
        &self.state
    }

    #[inline]
    pub fn rtc_state(&self) -> &UiRtcState {
        &self.rtc_state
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
        self.tray_available
    }

    #[inline]
    pub fn update_status(&self) -> &UpdateUiStatus {
        &self.update_status
    }

    pub fn send_update_command(&self, cmd: UpdateUiCommand) {
        if let Some(bridge) = &self.update_bridge {
            let _ = bridge.cmd_tx.try_send(cmd);
        }
    }

    pub fn trigger_update_action(&mut self, cx: &mut Context<Self>) {
        if self.update_status.supports_in_app_download && self.update_bridge.is_some() {
            self.active_modal = Some(ActiveModal::Settings);
            self.settings_tab = SettingsTab::General;
            if matches!(
                self.update_status.download_stage,
                UpdateDownloadStage::Idle | UpdateDownloadStage::Failed { .. }
            ) {
                self.send_update_command(UpdateUiCommand::StartInAppDownload);
            }
            cx.notify();
            return;
        }
        let cmd = self.update_status.update_command.clone();
        cx.write_to_clipboard(ClipboardItem::new_string(cmd));
        if self.update_bridge.is_some() {
            self.send_update_command(UpdateUiCommand::LaunchTerminalUpdate);
        } else {
            self.update_toast = Some("Update command copied to clipboard.".to_owned());
            cx.notify();
        }
    }

    #[inline]
    pub fn is_settings_open(&self) -> bool {
        self.active_modal == Some(ActiveModal::Settings)
    }

    /// Whether the 20 Hz mic-meter stream should be requested from the RTC host.
    fn mic_meter_detail_desired(&self) -> bool {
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

    /// Drops all decoded GPU `RenderImage`s (emoji/stickers + active video viewport textures)
    /// and halts any idle microphone test cleanly on close-to-tray, logout, or app exit.
    pub fn clear_gpu_resources(&mut self, mut window: Option<&mut Window>, cx: &mut App) {
        self.flush_main_room_draft();
        if self.mic_meter.testing_idle_mic || self.rtc_state.local_testing_mic {
            self.rtc_bridge.send(RtcViewCommand::SetIdleMicTest(false));
            self.mic_meter.testing_idle_mic = false;
        }
        if self.mic_meter_streaming {
            self.mic_meter_streaming = false;
            self.rtc_bridge
                .send(RtcViewCommand::SetMicMeterStreaming(false));
        }
        self.media_assets.clear_all(window.as_deref_mut(), cx);
        self.private_image_assets
            .clear_all(window.as_deref_mut(), cx);
        self.drop_lightbox_state(window.as_deref_mut(), cx);
        self.recovery_key_revealed = false;
        self.recovery_reset_confirm.cancel();
        self.recovery_key_input.update(cx, |inp, cx| inp.clear(cx));
        self.account_settings_form.reset(cx);
        self.video_viewport.update(cx, |vp, cx| {
            vp.clear_stream(window, cx);
        });
        report_main_viewport_visibility(None, false, cx);
        self.active_video_stream = None;
        self.available_video_streams.clear();
        self.local_preview.on_detached();
        if self.local_preview.last_dispatched_enabled == Some(true) {
            self.local_preview.last_dispatched_enabled = Some(false);
            self.rtc_bridge
                .send(RtcViewCommand::SetLocalScreensharePreviewEnabled(false));
        }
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

    pub fn join_call_in_room(&mut self, room_id: String) {
        if room_id.trim().is_empty() || self.rtc_state.connection.is_active() {
            return;
        }
        if self
            .state
            .incoming_call
            .as_ref()
            .is_some_and(|inc| inc.room_id == room_id)
        {
            self.dispatch(CoreCommand::DismissIncomingCall {
                room_id: Some(room_id.clone()),
            });
            if self.active_ringtone.is_some() {
                self.active_ringtone = None;
                self.dispatch_desktop(DesktopCommand::StopRingtone);
            }
        } else if self.state.active_call_member_count(&room_id) == 0 {
            let is_direct = self
                .state
                .rooms
                .iter()
                .find(|r| r.id == room_id)
                .is_some_and(|r| r.is_direct);
            let notification_type = if is_direct {
                CallNotificationType::Ring
            } else {
                CallNotificationType::Notify
            };
            self.dispatch(CoreCommand::SendCallNotification {
                room_id: room_id.clone(),
                notification_type,
            });
            if is_direct {
                self.outgoing_ringing_room_id = Some(room_id.clone());
                if self.active_ringtone != Some(RingtoneKind::OutgoingRingback) {
                    self.active_ringtone = Some(RingtoneKind::OutgoingRingback);
                    self.dispatch_desktop(DesktopCommand::StartRingtone {
                        kind: RingtoneKind::OutgoingRingback,
                    });
                }
            }
        }
        self.dispatch_rtc(RtcViewCommand::JoinCall { room_id });
    }

    pub fn confirm_takeover_call(&mut self, room_id: String, cx: &mut Context<Self>) {
        if room_id.trim().is_empty() || self.rtc_state.connection.is_active() {
            return;
        }
        self.dispatch_rtc(RtcViewCommand::ForceJoinCall { room_id });
        cx.notify();
    }

    pub fn cancel_takeover_call(&mut self, cx: &mut Context<Self>) {
        self.dispatch_rtc(RtcViewCommand::CancelTakeoverPrompt);
        cx.notify();
    }

    pub fn dismiss_call_notice(&mut self, cx: &mut Context<Self>) {
        self.dispatch_rtc(RtcViewCommand::DismissCallNotice);
        cx.notify();
    }

    pub fn handle_audio_device_notice(
        &mut self,
        notice: crate::rtc_bridge::UiAudioDeviceNotice,
        cx: &mut Context<Self>,
    ) {
        let generation = self.audio_device_toast.show(notice);
        cx.notify();
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(AUDIO_DEVICE_TOAST_TIMEOUT).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.audio_device_toast.expire_if_generation(generation) {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn handle_audio_device_toast_action(
        &mut self,
        action: AudioDeviceToastAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(notice) = self.audio_device_toast.notice.clone() else {
            return;
        };
        let effect = resolve_audio_device_toast_effect(&notice, action);
        self.audio_device_toast.dismiss();
        match effect {
            AudioDeviceToastEffect::DismissOnly => {}
            AudioDeviceToastEffect::Dispatch(cmd) => {
                self.dispatch_rtc(cmd);
            }
            AudioDeviceToastEffect::OpenAudioSettings => {
                self.open_settings_tab(SettingsTab::Audio, window, cx);
                return;
            }
        }
        cx.notify();
    }

    pub fn answer_incoming_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rtc_state.connection.is_active() {
            return;
        }
        let Some(inc) = self.state.incoming_call.clone() else {
            return;
        };
        if self.active_ringtone.is_some() {
            self.active_ringtone = None;
            self.dispatch_desktop(DesktopCommand::StopRingtone);
        }
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>().active_ringtone = None;
        }
        self.dispatch(CoreCommand::DismissIncomingCall {
            room_id: Some(inc.room_id.clone()),
        });
        if self.state.active_room_id != inc.room_id {
            self.dispatch(CoreCommand::SelectRoom(inc.room_id.clone()));
        }
        self.dispatch_rtc(RtcViewCommand::JoinCall {
            room_id: inc.room_id,
        });
        self.call_stage_override = CallStageOverride::Expanded;
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn decline_incoming_call(&mut self, cx: &mut Context<Self>) {
        let Some(room_id) = self.state.incoming_call.as_ref().map(|i| i.room_id.clone()) else {
            return;
        };
        if self.active_ringtone == Some(RingtoneKind::Incoming) {
            self.active_ringtone = None;
            self.dispatch_desktop(DesktopCommand::StopRingtone);
            if cx.has_global::<ForegroundCoordinator>() {
                cx.global_mut::<ForegroundCoordinator>().active_ringtone = None;
            }
        }
        self.dispatch(CoreCommand::DismissIncomingCall {
            room_id: Some(room_id),
        });
        cx.notify();
    }

    pub fn silence_incoming_call(&mut self, cx: &mut Context<Self>) {
        if self.state.incoming_call.is_none() {
            return;
        }
        if self.active_ringtone == Some(RingtoneKind::Incoming) {
            self.active_ringtone = None;
            self.dispatch_desktop(DesktopCommand::StopRingtone);
            if cx.has_global::<ForegroundCoordinator>() {
                cx.global_mut::<ForegroundCoordinator>().active_ringtone = None;
            }
        }
        self.dispatch(CoreCommand::SilenceIncomingCall);
        cx.notify();
    }

    fn sync_ringtone_state(&mut self, cx: &mut Context<Self>) {
        let call_active = self.rtc_state.connection.is_active();
        let outgoing = self.outgoing_ringing_room_id.is_some()
            && self.outgoing_ringing_room_id.as_deref() == self.rtc_state.active_room_id.as_deref();
        let desired = resolve_desired_ringtone(
            self.state.incoming_call.as_ref(),
            call_active,
            outgoing,
            self.rtc_state.participants.len(),
        );
        if desired != self.active_ringtone {
            self.active_ringtone = desired;
            match desired {
                Some(kind) => self.dispatch_desktop(DesktopCommand::StartRingtone { kind }),
                None => self.dispatch_desktop(DesktopCommand::StopRingtone),
            }
        }
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.outgoing_ringing_room_id = self.outgoing_ringing_room_id.clone();
            coord.active_ringtone = self.active_ringtone;
        }
    }

    fn schedule_incoming_call_expiry_timer(
        &mut self,
        event_id: String,
        room_id: String,
        expires_at_ms: u64,
        cx: &mut Context<Self>,
    ) {
        self.incoming_call_timer_gen = self.incoming_call_timer_gen.wrapping_add(1);
        let gen = self.incoming_call_timer_gen;
        let wait_ms = expires_at_ms
            .saturating_sub(current_unix_ms())
            .clamp(200, 65_000);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(Duration::from_millis(wait_ms)).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.incoming_call_timer_gen != gen {
                    return;
                }
                let still_same = shell
                    .state
                    .incoming_call
                    .as_ref()
                    .is_some_and(|inc| inc.event_id == event_id && inc.room_id == room_id);
                if still_same {
                    shell.dispatch(CoreCommand::DismissIncomingCall {
                        room_id: Some(room_id),
                    });
                    shell.sync_ringtone_state(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Returns `true` when the user is actively viewing the Call Stage in fullscreen mode.
    /// Reusable by future features (e.g. `v0.4.6` smart read receipts).
    #[inline]
    pub fn is_viewing_stage_fullscreen(&self) -> bool {
        matches!(self.state.auth, AuthState::LoggedIn(_))
            && self.stage_fullscreen
            && self.rtc_state.connection.is_active()
    }

    /// Returns the active connection health warning pill, if in a call and degraded.
    #[inline]
    pub fn active_connection_health_pill(&self) -> Option<crate::style::ConnectionHealthPillKind> {
        self.rtc_state
            .connection
            .is_active()
            .then(|| self.connection_health_pill.active())
            .flatten()
    }

    #[inline]
    fn fullscreen_chrome_pin_context(&self) -> FullscreenChromePinContext {
        FullscreenChromePinContext {
            has_video: self.active_video_stream.is_some(),
            mixer_popover_open: self.participant_mixer_popover.is_some(),
            preview_context_menu_open: self.local_preview.context_menu_pos.is_some()
                || self.remote_stream_context_menu.is_some(),
            encoder_rack_open: self.encoder_rack_open,
            modal_open: self.active_modal.is_some(),
            telemetry_hud_expanded: self.telemetry_hud_expanded,
        }
    }

    #[inline]
    pub fn is_fullscreen_chrome_visible(&self) -> bool {
        !self.is_viewing_stage_fullscreen()
            || self
                .fullscreen_chrome
                .is_visible(self.fullscreen_chrome_pin_context())
    }

    fn spawn_fullscreen_chrome_idle_timer(&mut self, cx: &mut Context<Self>) {
        let expected_gen = self.fullscreen_chrome.idle_timer_gen();
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let Ok(sleep_until) = this.update(cx, |shell, cx| {
                if !shell.is_viewing_stage_fullscreen() {
                    shell.fullscreen_chrome.on_exit_fullscreen();
                    return None;
                }
                let pin = shell.fullscreen_chrome_pin_context();
                match shell
                    .fullscreen_chrome
                    .on_timer_tick(expected_gen, Instant::now(), pin)
                {
                    FullscreenChromeTimerOutcome::Stale
                    | FullscreenChromeTimerOutcome::StopPinned => None,
                    FullscreenChromeTimerOutcome::SleepUntil(deadline) => Some(deadline),
                    FullscreenChromeTimerOutcome::Hide => {
                        cx.notify();
                        None
                    }
                }
            }) else {
                break;
            };
            let Some(deadline) = sleep_until else {
                break;
            };
            let wait = deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                continue;
            }
            bg.timer(wait).await;
        })
        .detach();
    }

    pub fn handle_fullscreen_pointer_move(&mut self, cx: &mut Context<Self>) {
        if !self.is_viewing_stage_fullscreen() {
            return;
        }
        let pin = self.fullscreen_chrome_pin_context();
        let action = self.fullscreen_chrome.on_pointer_move(Instant::now(), pin);
        if action.start_timer {
            self.spawn_fullscreen_chrome_idle_timer(cx);
        }
        if action.needs_notify {
            cx.notify();
        }
    }

    pub fn set_fullscreen_chrome_hovered(&mut self, hovered: bool, cx: &mut Context<Self>) {
        if !self.is_viewing_stage_fullscreen() {
            return;
        }
        let pin = self.fullscreen_chrome_pin_context();
        let action = self
            .fullscreen_chrome
            .on_hover_chrome(hovered, Instant::now(), pin);
        if action.start_timer {
            self.spawn_fullscreen_chrome_idle_timer(cx);
        }
        if action.needs_notify {
            cx.notify();
        }
    }

    pub fn sync_fullscreen_chrome_timer(&mut self, cx: &mut Context<Self>) {
        if !self.is_viewing_stage_fullscreen() {
            return;
        }
        let pin = self.fullscreen_chrome_pin_context();
        let action = self
            .fullscreen_chrome
            .ensure_timer_armed(Instant::now(), pin);
        if action.start_timer {
            self.spawn_fullscreen_chrome_idle_timer(cx);
        }
    }

    pub fn close_encoder_rack(&mut self, cx: &mut Context<Self>) {
        if self.encoder_rack_open {
            self.encoder_rack_open = false;
            self.sync_fullscreen_chrome_timer(cx);
            cx.notify();
        }
    }

    pub fn toggle_telemetry_hud(&mut self, cx: &mut Context<Self>) {
        self.telemetry_hud_expanded = !self.telemetry_hud_expanded;
        self.sync_fullscreen_chrome_timer(cx);
        cx.notify();
    }

    pub fn open_remote_stream_context_menu(
        &mut self,
        participant_id: String,
        track_id: Option<String>,
        display_name: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        self.local_preview.close_context_menu();
        self.remote_stream_context_menu = Some(RemoteStreamContextMenuState {
            participant_id,
            track_id,
            display_name,
            pos: (x, y),
        });
        cx.notify();
    }

    pub fn close_remote_stream_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.remote_stream_context_menu.take().is_some() {
            self.sync_fullscreen_chrome_timer(cx);
            cx.notify();
        }
    }

    pub fn set_main_window_hidden(
        &mut self,
        hidden: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.main_window_hidden == hidden {
            return;
        }
        self.main_window_hidden = hidden;
        if hidden {
            self.cancel_auto_mark_room_read();
        } else {
            self.schedule_auto_mark_room_read(cx);
        }
        self.sync_video_viewport_visibility(window, cx);
    }

    pub fn set_main_window_active(&mut self, active: bool, cx: &mut Context<Self>) {
        if self.main_window_active == active {
            return;
        }
        self.main_window_active = active;
        if active {
            self.schedule_auto_mark_room_read(cx);
        } else {
            self.cancel_auto_mark_room_read();
        }
    }

    #[inline]
    pub fn is_layout_b_chat_drawer_collapsed(&self) -> bool {
        self.state.layout == LayoutMode::LayoutB
            && crate::layouts::layout_b::layout_b_shows_call_stage(&self.rtc_state.connection)
            && !self.state.right_chat_drawer_open
    }

    #[inline]
    pub fn can_auto_mark_active_room_read(&self) -> bool {
        can_auto_mark_room_read(AutoReadEligibility {
            logged_in: matches!(self.state.auth, AuthState::LoggedIn(_)),
            has_active_room: !self.state.active_room_id.trim().is_empty(),
            main_window_hidden: self.main_window_hidden,
            main_window_active: self.main_window_active,
            viewing_stage_fullscreen: self.is_viewing_stage_fullscreen(),
            layout_b_drawer_collapsed: self.is_layout_b_chat_drawer_collapsed(),
            main_timeline_scrolled_up: self.main_timeline_scrolled_up,
        })
    }

    #[inline]
    pub fn cancel_auto_mark_room_read(&mut self) {
        self.auto_read_generation = self.auto_read_generation.wrapping_add(1);
    }

    pub fn set_remote_video_watching(
        &mut self,
        participant_id: String,
        track_id: String,
        watching: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.dispatch_rtc(RtcViewCommand::SetRemoteScreenshareWatching {
            participant_id: participant_id.clone(),
            video_track_id: track_id.clone(),
            subscribed: watching,
        });
        if !watching {
            if self
                .remote_stream_context_menu
                .as_ref()
                .is_some_and(|m| m.participant_id == participant_id)
            {
                self.remote_stream_context_menu = None;
                self.sync_fullscreen_chrome_timer(cx);
            }
            let key = (participant_id, track_id);
            if self.popped_out_stream_key.as_ref() == Some(&key) {
                self.popped_out_stream_key = None;
                let _ = close_popout_window_internally(cx);
            }
            let fallback = if cx.has_global::<ForegroundCoordinator>() {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                coord.attached_video_streams.remove(&key);
                coord
                    .attached_video_streams
                    .iter()
                    .find(|(k, _)| !is_local_preview_stream_key(k))
                    .or_else(|| coord.attached_video_streams.iter().next())
                    .map(|(k, v)| (k.clone(), v.clone()))
            } else {
                None
            };
            self.detach_remote_video_stream(&key, fallback, window, cx);
            if self.stage_fullscreen && self.active_video_stream.is_none() {
                self.set_stage_fullscreen(false, window, cx);
            }
        }
    }

    pub fn pop_out_remote_video(
        &mut self,
        key: (String, String),
        display_name: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if is_local_preview_stream_key(&key) {
            return;
        }
        let has_stream = cx
            .try_global::<ForegroundCoordinator>()
            .is_some_and(|c| c.attached_video_streams.contains_key(&key));
        if !has_stream {
            return;
        }
        if self.stage_fullscreen {
            self.set_stage_fullscreen(false, window, cx);
        }
        self.remote_stream_context_menu = None;
        if self.video_viewport.read(cx).active_stream_key() == Some(&key) {
            self.video_viewport.update(cx, |vp, cx| {
                vp.clear_stream(Some(window), cx);
            });
        }
        self.popped_out_stream_key = Some(key.clone());
        open_or_replace_stream_popout(key, display_name, cx);
        cx.notify();
    }

    pub fn dock_back_remote_video(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let _ = close_popout_window_internally(cx);
        if let Some(key) = self.popped_out_stream_key.take() {
            if self.available_video_streams.contains(&key) {
                self.active_video_stream = Some(key);
            }
            self.sync_video_viewport_visibility(window, cx);
            cx.notify();
        }
    }

    pub fn set_stage_fullscreen(
        &mut self,
        fullscreen: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let logged_in = matches!(self.state.auth, AuthState::LoggedIn(_));
        let call_active = self.rtc_state.connection.is_active();
        if fullscreen {
            if !can_enter_stage_fullscreen(logged_in, call_active) {
                return;
            }
            self.stage_fullscreen = true;
            self.call_stage_override = CallStageOverride::Expanded;
            self.cancel_auto_mark_room_read();
            let action = self
                .fullscreen_chrome
                .on_enter_fullscreen(Instant::now(), self.fullscreen_chrome_pin_context());
            if action.start_timer {
                self.spawn_fullscreen_chrome_idle_timer(cx);
            }
            if !window.is_fullscreen() {
                window.toggle_fullscreen();
                self.stage_fullscreen_entered_os = true;
            } else {
                self.stage_fullscreen_entered_os = false;
            }
        } else if self.stage_fullscreen {
            self.stage_fullscreen = false;
            self.fullscreen_chrome.on_exit_fullscreen();
            if self.stage_fullscreen_entered_os && window.is_fullscreen() {
                window.toggle_fullscreen();
            }
            self.stage_fullscreen_entered_os = false;
            self.schedule_auto_mark_room_read(cx);
        } else {
            return;
        }
        self.remote_stream_context_menu = None;
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.stage_fullscreen = self.stage_fullscreen;
            coord.maybe_emit_perf_state();
        }
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn toggle_stage_fullscreen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.set_stage_fullscreen(!self.stage_fullscreen, window, cx);
    }

    #[inline]
    pub fn is_dragging_stage_vertical(&self) -> bool {
        matches!(
            self.active_resize_drag,
            Some(ActiveResizeDrag::StageVertical { .. })
        )
    }

    #[inline]
    pub fn is_dragging_layout_b_drawer(&self) -> bool {
        matches!(
            self.active_resize_drag,
            Some(ActiveResizeDrag::LayoutBDrawerHorizontal { .. })
        )
    }

    pub fn start_stage_vertical_resize(
        &mut self,
        start_y_px: f32,
        container_height_px: f32,
        cx: &mut Context<Self>,
    ) {
        self.active_resize_drag = Some(ActiveResizeDrag::StageVertical {
            start_y_px,
            start_ratio: clamp_stage_split_ratio(self.stage_split_ratio),
            container_height_px,
        });
        cx.notify();
    }

    pub fn start_layout_b_drawer_resize(&mut self, start_x_px: f32, cx: &mut Context<Self>) {
        self.active_resize_drag = Some(ActiveResizeDrag::LayoutBDrawerHorizontal {
            start_x_px,
            start_width_px: clamp_layout_b_drawer_width(self.layout_b_drawer_width_px),
        });
        cx.notify();
    }

    pub fn update_active_resize_drag(
        &mut self,
        mouse_x_px: f32,
        mouse_y_px: f32,
        cx: &mut Context<Self>,
    ) {
        let Some(drag) = self.active_resize_drag else {
            return;
        };
        let changed = match drag {
            ActiveResizeDrag::StageVertical {
                start_y_px,
                start_ratio,
                container_height_px,
            } => {
                let next = compute_dragged_stage_split_ratio(
                    start_ratio,
                    start_y_px,
                    mouse_y_px,
                    container_height_px,
                );
                let diff = (self.stage_split_ratio - next).abs() > 0.001;
                self.stage_split_ratio = next;
                diff
            }
            ActiveResizeDrag::LayoutBDrawerHorizontal {
                start_x_px,
                start_width_px,
            } => {
                let next =
                    compute_dragged_layout_b_drawer_width(start_width_px, start_x_px, mouse_x_px);
                let diff = (self.layout_b_drawer_width_px - next).abs() > 0.5;
                self.layout_b_drawer_width_px = next;
                diff
            }
        };
        if changed {
            cx.notify();
        }
    }

    pub fn finish_active_resize_drag(&mut self, cx: &mut Context<Self>) {
        if self.active_resize_drag.take().is_some() {
            cx.notify();
        }
    }

    pub fn maybe_join_voice_on_double_click(
        &mut self,
        room_id: &str,
        is_voice: bool,
        click_count: usize,
    ) {
        if should_join_voice_room_on_click(
            is_voice,
            click_count,
            self.rtc_state.connection.is_active(),
            self.rtc_state.active_room_id.as_deref(),
            room_id,
        ) {
            self.join_call_in_room(room_id.to_owned());
        }
    }

    pub fn has_active_call_video(&self) -> bool {
        crate::views::call_stage::has_active_call_video(
            &self.rtc_state,
            self.active_video_stream.as_ref(),
            &self.available_video_streams,
        )
    }

    pub fn disconnect_call(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.call_stage_override = CallStageOverride::Auto;
        self.outgoing_ringing_room_id = None;
        if self.stage_fullscreen {
            self.set_stage_fullscreen(false, window, cx);
        }
        self.remote_stream_context_menu = None;
        if self.popped_out_stream_key.take().is_some() {
            let _ = close_popout_window_internally(cx);
        }
        self.telemetry_hud_expanded = false;
        self.encoder_rack_open = false;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.screenshare_audio_warning.dismiss();
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>()
                .screenshare_audio_warning
                .dismiss();
        }
        self.dispatch_rtc(RtcViewCommand::LeaveCall);
        self.sync_ringtone_state(cx);
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn toggle_local_screenshare_audio(&mut self) {
        if let Some(cmd) = build_toggle_screenshare_audio_command(&self.rtc_state) {
            self.dispatch_rtc(cmd);
        }
    }

    pub fn handle_rtc_error(&mut self, scope: &str, message: &str, cx: &mut Context<Self>) {
        if self.screenshare_audio_warning.on_rtc_error(scope, message) {
            cx.notify();
        }
    }

    pub fn dismiss_screenshare_audio_warning(&mut self, cx: &mut Context<Self>) {
        let dismissed = self
            .screenshare_audio_warning
            .active_message()
            .map(str::to_owned);
        if self.screenshare_audio_warning.dismiss() {
            if cx.has_global::<ForegroundCoordinator>() {
                cx.global_mut::<ForegroundCoordinator>()
                    .screenshare_audio_warning
                    .dismiss();
            }
            if dismissed.is_some() && self.rtc_state.last_error == dismissed {
                self.dispatch_rtc(RtcViewCommand::DismissError);
            }
            cx.notify();
        }
    }

    pub fn open_encoder_rack(&mut self, tab: EncoderRackTab, cx: &mut Context<Self>) {
        let prev_tab = self.encoder_rack_form.tab;
        let opening_drawer = !self.encoder_rack_open;
        let targets_empty =
            self.rtc_state.capture_targets.is_empty() && self.rtc_state.audio_targets.is_empty();
        self.encoder_rack_form.tab = tab;
        self.encoder_rack_open = true;
        if should_refresh_targets_on_encoder_rack_action(
            opening_drawer,
            prev_tab,
            tab,
            targets_empty,
        ) {
            self.dispatch_rtc(RtcViewCommand::RefreshCaptureTargets);
        }
        cx.notify();
    }

    pub fn select_encoder_rack_tab(&mut self, tab: EncoderRackTab, cx: &mut Context<Self>) {
        let prev_tab = self.encoder_rack_form.tab;
        let targets_empty =
            self.rtc_state.capture_targets.is_empty() && self.rtc_state.audio_targets.is_empty();
        self.encoder_rack_form.tab = tab;
        if should_refresh_targets_on_encoder_rack_action(false, prev_tab, tab, targets_empty) {
            self.dispatch_rtc(RtcViewCommand::RefreshCaptureTargets);
        }
        cx.notify();
    }

    pub fn submit_screenshare_config(&mut self, is_update: bool, cx: &mut Context<Self>) {
        match self
            .encoder_rack_form
            .build_validated_config(&self.rtc_state.hardware, cx)
        {
            Ok(cfg) => {
                if is_update {
                    self.dispatch_rtc(RtcViewCommand::UpdateScreenshare(cfg));
                } else {
                    self.dispatch_rtc(RtcViewCommand::StartScreenshare(cfg));
                }
            }
            Err(err) => {
                self.encoder_rack_form.validation_error = Some(err);
            }
        }
        cx.notify();
    }

    pub fn confirm_dual_gpu_setup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let gpu_id = self.gpu_setup_form.selected_ui_gpu_id.clone();
        let gpu_device_id = gpu_id
            .as_deref()
            .and_then(|id| self.rtc_state.hardware.gpu_by_id(id))
            .map(|g| g.device_id);
        let default_encoder = self.gpu_setup_form.selected_encoder;
        self.encoder_rack_form.draft.preferred_backend = default_encoder;
        self.dispatch_rtc(RtcViewCommand::SaveGraphicsPreferences {
            ui_gpu_id: gpu_id,
            ui_gpu_device_id: gpu_device_id,
            default_encoder,
            mark_prompt_completed: true,
        });
        if self.active_modal == Some(ActiveModal::DualGpuSetup) {
            self.active_modal = None;
        }
        if matches!(self.state.auth, AuthState::LoggedIn(_)) {
            self.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.login_form.focus_initial(window, cx);
        }
        cx.notify();
    }

    #[inline]
    pub fn is_watching_local_preview(&self) -> bool {
        self.local_preview.attached
            && self.local_preview.watching
            && self
                .active_video_stream
                .as_ref()
                .is_some_and(is_local_preview_stream_key)
    }

    pub fn sync_local_preview_backend_flag(&mut self) {
        let active_is_local = self
            .active_video_stream
            .as_ref()
            .is_some_and(is_local_preview_stream_key);
        let eff = self
            .local_preview
            .effective_backend_enabled(active_is_local, self.is_call_stage_currently_visible());
        if self.local_preview.last_dispatched_enabled != Some(eff) {
            self.local_preview.last_dispatched_enabled = Some(eff);
            self.dispatch_rtc(RtcViewCommand::SetLocalScreensharePreviewEnabled(eff));
        }
    }

    pub fn open_local_preview_context_menu(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.open_context_menu(x, y);
        cx.notify();
    }

    pub fn close_local_preview_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.local_preview.close_context_menu() {
            self.sync_fullscreen_chrome_timer(cx);
            cx.notify();
        }
    }

    pub fn toggle_voice_details_popover(&mut self, x: f32, y: f32, cx: &mut Context<Self>) {
        if self.voice_details_popover.take().is_some() {
            cx.notify();
            return;
        }
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.voice_details_popover = Some(VoiceDetailsPopoverState { anchor_pos: (x, y) });
        cx.notify();
    }

    pub fn close_voice_details_popover(&mut self, cx: &mut Context<Self>) {
        if self.voice_details_popover.take().is_some() {
            cx.notify();
        }
    }

    pub fn open_participant_volume_mixer(
        &mut self,
        participant_id: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        let own_user_id = self.state.auth.user_id();
        let allowed = self
            .rtc_state
            .participants
            .get(&participant_id)
            .is_some_and(|p| can_open_participant_mixer(p, &self.rtc_state, own_user_id));
        if !allowed {
            return;
        }
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.space_header_actions_menu = None;
        self.voice_details_popover = None;
        self.pinned_popover = None;
        self.member_action_popover = None;
        self.local_preview.close_context_menu();
        self.participant_mixer_popover = Some(ParticipantMixerPopoverState {
            participant_id,
            anchor_pos: (x, y),
        });
        cx.notify();
    }

    pub fn toggle_participant_volume_mixer(
        &mut self,
        participant_id: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        if self
            .participant_mixer_popover
            .as_ref()
            .is_some_and(|p| p.participant_id == participant_id)
        {
            self.participant_mixer_popover = None;
            cx.notify();
            return;
        }
        self.open_participant_volume_mixer(participant_id, x, y, cx);
    }

    pub fn close_participant_volume_mixer(&mut self, cx: &mut Context<Self>) {
        if self.participant_mixer_popover.take().is_some() {
            self.sync_fullscreen_chrome_timer(cx);
            cx.notify();
        }
    }

    #[inline]
    pub fn is_participant_volume_mixer_open_for(&self, participant_id: &str) -> bool {
        self.participant_mixer_popover
            .as_ref()
            .is_some_and(|p| p.participant_id == participant_id)
    }

    pub fn toggle_members_panel(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let active_room_id = self.state.active_room_id.clone();
        if active_room_id.trim().is_empty() {
            return;
        }
        let was_open = self.members_panel_open;
        let cmds = transition_toggle_members_panel(
            &mut self.members_panel_open,
            &mut self.search_panel_open,
            &mut self.members_invite_open,
            &mut self.members_invite_error,
            &mut self.member_action_popover,
            &active_room_id,
            self.state.active_thread_root_id.as_deref(),
        );
        if was_open {
            self.members_invite_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.member_moderation_reason_input
                .update(cx, |inp, cx| inp.clear(cx));
        } else {
            self.sidebar_room_context_menu = None;
            self.room_header_actions_menu = None;
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.pinned_popover = None;
            self.search_jump_notice = None;
            self.local_preview.close_context_menu();
        }
        for cmd in cmds {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn close_members_panel(&mut self, cx: &mut Context<Self>) {
        let changed = self.members_panel_open
            || self.members_invite_open
            || self.members_invite_error.is_some()
            || self.member_action_popover.is_some();
        self.members_panel_open = false;
        self.members_invite_open = false;
        self.members_invite_error = None;
        self.member_action_popover = None;
        self.members_invite_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        if changed {
            cx.notify();
        }
    }

    pub fn refresh_room_members(&mut self, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        self.dispatch(CoreCommand::FetchRoomMembers { room_id });
        cx.notify();
    }

    pub fn toggle_members_invite_bar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.members_invite_open {
            self.close_members_invite_bar(cx);
            return;
        }
        self.members_invite_open = true;
        self.members_invite_error = None;
        self.members_invite_input.update(cx, |inp, cx| {
            inp.clear(cx);
            inp.focus(window, cx);
        });
        cx.notify();
    }

    pub fn close_members_invite_bar(&mut self, cx: &mut Context<Self>) {
        if self.members_invite_open || self.members_invite_error.is_some() {
            self.members_invite_open = false;
            self.members_invite_error = None;
            self.members_invite_input
                .update(cx, |inp, cx| inp.clear(cx));
            cx.notify();
        }
    }

    pub fn submit_member_invite(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        let raw = self.members_invite_input.read(cx).text().to_owned();
        match validate_matrix_user_id(&raw) {
            Ok(user_id) => {
                self.dispatch(CoreCommand::InviteUserToRoom { room_id, user_id });
                self.members_invite_open = false;
                self.members_invite_error = None;
                self.members_invite_input
                    .update(cx, |inp, cx| inp.clear(cx));
                self.restore_workspace_focus(window, cx);
                cx.notify();
            }
            Err(err) => {
                self.members_invite_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn open_member_action_popover(
        &mut self,
        room_id: String,
        member: RoomMemberItem,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.pinned_popover = None;
        self.local_preview.close_context_menu();
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.member_action_popover = MemberActionPopoverState::open(room_id, member, x, y);
        cx.notify();
    }

    pub fn close_member_action_popover(&mut self, cx: &mut Context<Self>) {
        if self.member_action_popover.take().is_some() {
            self.member_moderation_reason_input
                .update(cx, |inp, cx| inp.clear(cx));
            cx.notify();
        }
    }

    pub fn request_member_moderation(
        &mut self,
        kind: ModerationActionKind,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(popover) = self.member_action_popover.as_mut() {
            popover.request_moderation(kind);
            self.member_moderation_reason_input.update(cx, |inp, cx| {
                inp.clear(cx);
                inp.focus(window, cx);
            });
            cx.notify();
        }
    }

    pub fn cancel_member_moderation(&mut self, cx: &mut Context<Self>) {
        if let Some(popover) = self.member_action_popover.as_mut() {
            if popover.pending_moderation.is_some() {
                popover.cancel_moderation();
                self.member_moderation_reason_input
                    .update(cx, |inp, cx| inp.clear(cx));
                cx.notify();
            }
        }
    }

    pub fn confirm_member_moderation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw_reason = self
            .member_moderation_reason_input
            .read(cx)
            .text()
            .to_owned();
        let Some(cmd) = self
            .member_action_popover
            .as_ref()
            .and_then(|p| p.build_moderation_command(&raw_reason))
        else {
            return;
        };
        self.member_action_popover = None;
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.dispatch(cmd);
        self.restore_workspace_focus(window, cx);
        cx.notify();
    }

    pub fn start_dm_with_member(&mut self, user_id: String, cx: &mut Context<Self>) {
        self.member_action_popover = None;
        self.member_moderation_reason_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.dispatch(CoreCommand::StartDirectMessage { user_id });
        cx.notify();
    }

    pub fn open_thread(&mut self, root_id: String, cx: &mut Context<Self>) {
        transition_open_thread_closes_members(
            &mut self.members_panel_open,
            &mut self.search_panel_open,
            &mut self.members_invite_open,
            &mut self.members_invite_error,
            &mut self.member_action_popover,
        );
        self.search_jump_notice = None;
        self.dispatch(CoreCommand::SelectThread(Some(root_id)));
        cx.notify();
    }

    pub fn toggle_search_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let active_room_id = self.state.active_room_id.clone();
        if active_room_id.trim().is_empty() {
            return;
        }
        let cmds = transition_toggle_search_panel(
            &mut self.search_panel_open,
            &mut self.members_panel_open,
            &mut self.members_invite_open,
            &mut self.members_invite_error,
            &mut self.member_action_popover,
            &active_room_id,
            self.state.active_thread_root_id.as_deref(),
        );
        if self.search_panel_open {
            self.sidebar_room_context_menu = None;
            self.room_header_actions_menu = None;
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.pinned_popover = None;
            self.local_preview.close_context_menu();
            self.search_jump_notice = None;
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.search_jump_notice = None;
            self.restore_workspace_focus(window, cx);
        }
        for cmd in cmds {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn handle_ctrl_f_shortcut(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_modal.is_some()
            || self.state.auth.user_id().is_none()
            || self.state.active_room_id.trim().is_empty()
            || self.state.active_room().is_some_and(|r| r.is_invited)
        {
            return;
        }
        if !self.search_panel_open {
            self.toggle_search_panel(window, cx);
        } else {
            self.search_input
                .update(cx, |input, cx| input.focus(window, cx));
            cx.notify();
        }
    }

    pub fn close_search_panel(&mut self, cx: &mut Context<Self>) {
        if self.search_panel_open || self.search_jump_notice.is_some() {
            self.search_panel_open = false;
            self.search_jump_notice = None;
            cx.notify();
        }
    }

    fn on_search_input_changed(&mut self, cx: &mut Context<Self>) {
        self.search_jump_notice = None;
        self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
        let query = self.search_input.read(cx).text().trim().to_owned();
        if query.is_empty() {
            if self.state.room_search.is_some() {
                self.dispatch(CoreCommand::ClearRoomSearch);
            }
            cx.notify();
            return;
        }
        if !self.search_panel_open {
            return;
        }
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        let gen = self.search_debounce_generation;
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(std::time::Duration::from_millis(180)).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.search_debounce_generation == gen
                    && shell.search_panel_open
                    && shell.state.active_room_id == room_id
                {
                    let current = shell.search_input.read(cx).text().trim().to_owned();
                    if !current.is_empty() {
                        shell.dispatch(CoreCommand::SearchRoomMessages {
                            room_id,
                            query: current,
                        });
                    }
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn submit_room_search(&mut self, cx: &mut Context<Self>) {
        self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
        self.search_jump_notice = None;
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        let query = self.search_input.read(cx).text().trim().to_owned();
        if query.is_empty() {
            self.dispatch(CoreCommand::ClearRoomSearch);
        } else {
            self.dispatch(CoreCommand::SearchRoomMessages { room_id, query });
        }
        cx.notify();
    }

    pub fn clear_room_search(&mut self, cx: &mut Context<Self>) {
        self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
        self.search_jump_notice = None;
        self.search_input.update(cx, |inp, cx| inp.clear(cx));
        self.dispatch(CoreCommand::ClearRoomSearch);
        cx.notify();
    }

    pub fn toggle_pinned_popover(
        &mut self,
        room_id: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        if self
            .pinned_popover
            .as_ref()
            .is_some_and(|p| p.room_id == room_id)
        {
            self.pinned_popover = None;
            cx.notify();
            return;
        }
        self.sidebar_room_context_menu = None;
        self.room_header_actions_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.member_action_popover = None;
        self.local_preview.close_context_menu();
        self.pinned_popover = PinnedPopoverState::open(room_id.clone(), x, y);
        if self.pinned_popover.is_some() {
            self.dispatch(CoreCommand::FetchPinnedMessages { room_id });
        }
        cx.notify();
    }

    pub fn close_pinned_popover(&mut self, cx: &mut Context<Self>) {
        if self.pinned_popover.take().is_some() {
            cx.notify();
        }
    }

    pub fn jump_to_timeline_event(
        &mut self,
        room_id: &str,
        event_id: &str,
        close_pinned_on_found: bool,
        cx: &mut Context<Self>,
    ) {
        if self.state.active_room_id != room_id {
            return;
        }
        let items = self.state.main_timeline_for_active_room();
        if resolve_timeline_jump_target_index(&items, event_id).is_some() {
            self.highlighted_event_id = Some((room_id.to_owned(), event_id.to_owned()));
            self.highlight_generation = self.highlight_generation.wrapping_add(1);
            let generation = self.highlight_generation;
            self.search_jump_notice = None;
            if close_pinned_on_found {
                self.pinned_popover = None;
            } else if let Some(pop) = self.pinned_popover.as_mut() {
                pop.jump_notice = None;
            }
            self.sync_timeline_lists();
            if let Some(idx) = resolve_timeline_jump_target_index(
                &self.state.main_timeline_for_active_room(),
                event_id,
            ) {
                self.main_timeline_list.scroll_to_reveal_item(idx);
            }

            let bg = cx.background_executor().clone();
            cx.spawn(async move |this, cx| {
                bg.timer(JUMP_HIGHLIGHT_DURATION).await;
                let _ = this.update(cx, |shell, cx| {
                    if should_clear_highlight_for_generation(shell.highlight_generation, generation)
                        && shell.highlighted_event_id.is_some()
                    {
                        shell.highlighted_event_id = None;
                        shell.sync_timeline_lists();
                        cx.notify();
                    }
                });
            })
            .detach();
            cx.notify();
        } else {
            let notice =
                "Older message not in loaded history yet — load more history to jump.".to_owned();
            if close_pinned_on_found {
                if let Some(pop) = self.pinned_popover.as_mut() {
                    pop.jump_notice = Some(notice);
                }
            } else {
                self.search_jump_notice = Some(notice);
            }
            cx.notify();
        }
    }

    pub fn toggle_room_header_actions_menu(
        &mut self,
        room_id: String,
        room_label: String,
        is_direct: bool,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        let trimmed = room_id.trim();
        if self
            .room_header_actions_menu
            .as_ref()
            .is_some_and(|menu| menu.room_id == trimmed)
        {
            self.room_header_actions_menu = None;
            cx.notify();
            return;
        }
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.room_header_actions_menu =
            RoomHeaderActionsMenuState::open(room_id, room_label, is_direct, x, y);
        cx.notify();
    }

    pub fn close_room_header_actions_menu(&mut self, cx: &mut Context<Self>) {
        if self.room_header_actions_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn toggle_space_header_actions_menu(
        &mut self,
        space_id: String,
        space_name: String,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        let trimmed = space_id.trim();
        if trimmed.is_empty() || trimmed == SYNTHETIC_DM_SPACE_ID {
            self.space_header_actions_menu = None;
            cx.notify();
            return;
        }
        if self
            .space_header_actions_menu
            .as_ref()
            .is_some_and(|menu| menu.space_id == trimmed)
        {
            self.space_header_actions_menu = None;
            cx.notify();
            return;
        }
        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.space_header_actions_menu = Some(SpaceHeaderActionsMenuState {
            space_id: trimmed.to_owned(),
            space_name,
            anchor_pos: (x, y),
        });
        cx.notify();
    }

    pub fn close_space_header_actions_menu(&mut self, cx: &mut Context<Self>) {
        if self.space_header_actions_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn request_room_header_actions_leave(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.room_header_actions_menu.as_mut() {
            menu.request_leave_confirmation();
            cx.notify();
        }
    }

    pub fn cancel_room_header_actions_leave(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.room_header_actions_menu.as_mut() {
            menu.cancel_leave_confirmation();
            cx.notify();
        }
    }

    pub fn confirm_room_header_actions_leave(&mut self, cx: &mut Context<Self>) {
        let Some(mut menu) = self.room_header_actions_menu.take() else {
            return;
        };
        if let Some(cmd) = menu.confirm_leave_command() {
            if self
                .sidebar_room_context_menu
                .as_ref()
                .is_some_and(|ctx_menu| ctx_menu.room_id == menu.room_id)
            {
                self.sidebar_room_context_menu = None;
            }
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn open_sidebar_room_context_menu(
        &mut self,
        room_id: String,
        room_label: String,
        is_direct: bool,
        x: f32,
        y: f32,
        cx: &mut Context<Self>,
    ) {
        self.local_preview.close_context_menu();
        self.room_header_actions_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        let is_joined = self
            .state
            .rooms
            .iter()
            .any(|r| r.id == room_id && !r.is_invited);
        let should_fetch_notif =
            is_joined && !self.state.room_notification_modes.contains_key(&room_id);
        let fetch_room_id = room_id.clone();
        self.sidebar_room_context_menu =
            SidebarRoomContextMenuState::open(room_id, room_label, is_direct, x, y);
        if should_fetch_notif {
            self.dispatch(CoreCommand::FetchRoomNotificationMode {
                room_id: fetch_room_id,
            });
        }
        cx.notify();
    }

    pub fn request_sidebar_room_context_menu_leave(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.sidebar_room_context_menu.as_mut() {
            menu.request_leave_confirmation();
            cx.notify();
        }
    }

    pub fn confirm_sidebar_room_context_menu_leave(&mut self, cx: &mut Context<Self>) {
        let Some(mut menu) = self.sidebar_room_context_menu.take() else {
            return;
        };
        if let Some(cmd) = menu.confirm_leave_command() {
            if self
                .room_header_actions_menu
                .as_ref()
                .is_some_and(|hdr| hdr.room_id == menu.room_id)
            {
                self.room_header_actions_menu = None;
            }
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn close_sidebar_room_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.sidebar_room_context_menu.take().is_some() {
            cx.notify();
        }
    }

    pub fn toggle_local_screenshare_preview(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let next = !self.is_watching_local_preview();
        self.set_local_preview_watching(next, window, cx);
    }

    pub fn set_local_preview_watching(
        &mut self,
        watching: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let prev_watching = self.local_preview.watching;
        self.local_preview.set_watching(watching);
        if prev_watching != watching {
            tracing::info!(
                watching,
                attached = self.local_preview.attached,
                "UI local screenshare preview watching toggled"
            );
        }
        let local_key = local_preview_stream_key();

        if watching {
            if let Some(rx) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.attached_video_streams.get(&local_key).cloned())
            {
                self.local_preview.attached = true;
                if !self.available_video_streams.contains(&local_key) {
                    self.available_video_streams.push(local_key.clone());
                }
                self.active_video_stream = Some(local_key.clone());
                self.call_stage_override = CallStageOverride::Expanded;
                if self.is_call_stage_currently_visible() {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.attach_stream(local_key, rx, Some(window), cx);
                    });
                }
            }
        } else if self
            .active_video_stream
            .as_ref()
            .is_some_and(is_local_preview_stream_key)
        {
            let remote_fb = cx.try_global::<ForegroundCoordinator>().and_then(|c| {
                c.attached_video_streams
                    .iter()
                    .find(|(k, _)| !is_local_preview_stream_key(k))
                    .map(|(k, v)| (k.clone(), v.clone()))
            });
            if let Some((fb_key, fb_rx)) = remote_fb {
                self.active_video_stream = Some(fb_key.clone());
                self.attach_or_clear_viewport_for_visibility(fb_key, fb_rx, window, cx);
            } else {
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }

        self.sync_local_preview_backend_flag();
        cx.notify();
    }

    pub fn stop_screenshare(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        tracing::info!("UI Stop Share triggered");
        self.screenshare_audio_warning.dismiss();
        if cx.has_global::<ForegroundCoordinator>() {
            cx.global_mut::<ForegroundCoordinator>()
                .screenshare_audio_warning
                .dismiss();
        }
        self.local_preview.on_detached();
        let local_key = local_preview_stream_key();
        self.available_video_streams.retain(|k| k != &local_key);

        if self
            .active_video_stream
            .as_ref()
            .is_some_and(is_local_preview_stream_key)
        {
            let remote_fb = cx.try_global::<ForegroundCoordinator>().and_then(|c| {
                c.attached_video_streams
                    .iter()
                    .find(|(k, _)| !is_local_preview_stream_key(k))
                    .map(|(k, v)| (k.clone(), v.clone()))
            });
            if let Some((fb_key, fb_rx)) = remote_fb {
                self.active_video_stream = Some(fb_key.clone());
                self.attach_or_clear_viewport_for_visibility(fb_key, fb_rx, window, cx);
            } else {
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }

        self.local_preview.last_dispatched_enabled = Some(false);
        self.dispatch_rtc(RtcViewCommand::SetLocalScreensharePreviewEnabled(false));
        self.dispatch_rtc(RtcViewCommand::StopScreenshare);
        cx.notify();
    }

    fn report_main_viewport_state(&self, cx: &mut App) {
        let main_remote_key = self
            .video_viewport
            .read(cx)
            .active_stream_key()
            .filter(|k| !is_local_preview_stream_key(k))
            .cloned();
        let visible = !self.main_window_hidden && main_remote_key.is_some();
        report_main_viewport_visibility(main_remote_key, visible, cx);
    }

    fn attach_or_clear_viewport_for_visibility(
        &mut self,
        key: (String, String),
        rx: UiVideoFrameReceiver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.popped_out_stream_key.as_ref() == Some(&key) {
            self.video_viewport.update(cx, |vp, cx| {
                vp.clear_stream(Some(window), cx);
            });
            self.report_main_viewport_state(cx);
            return;
        }
        if self.is_call_stage_currently_visible() {
            self.video_viewport.update(cx, |vp, cx| {
                vp.attach_stream(key, rx, Some(window), cx);
            });
        } else {
            self.video_viewport.update(cx, |vp, cx| {
                vp.clear_stream(Some(window), cx);
            });
        }
        self.report_main_viewport_state(cx);
    }

    pub fn select_video_stream(
        &mut self,
        key: (String, String),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let rx_opt = cx
            .try_global::<ForegroundCoordinator>()
            .and_then(|c| c.attached_video_streams.get(&key).cloned());
        if let Some(rx) = rx_opt {
            if is_local_preview_stream_key(&key) {
                let prev_watching = self.local_preview.watching;
                self.local_preview.set_watching(true);
                if !prev_watching {
                    tracing::info!(
                        watching = true,
                        attached = self.local_preview.attached,
                        "UI local screenshare preview watching toggled"
                    );
                }
            } else {
                self.local_preview.close_context_menu();
            }
            self.active_video_stream = Some(key.clone());
            if self.popped_out_stream_key.as_ref() == Some(&key) {
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            } else if self.is_call_stage_currently_visible() {
                self.video_viewport.update(cx, |vp, cx| {
                    vp.attach_stream(key, rx, Some(window), cx);
                });
            }
            self.sync_local_preview_backend_flag();
            cx.notify();
        }
    }

    pub fn is_call_stage_currently_visible(&self) -> bool {
        if should_suspend_main_viewport(self.main_window_hidden) {
            return false;
        }
        if self.stage_fullscreen
            && self.rtc_state.connection.is_active()
            && matches!(self.state.auth, AuthState::LoggedIn(_))
        {
            return true;
        }
        let is_voice_room = self
            .state
            .active_room()
            .is_some_and(|r| r.kind == ratrix_core::RoomKind::Voice);
        crate::layouts::shared::CallUiVisibility::compute_with_media(
            self.state.layout,
            self.rtc_state.connection.is_active(),
            self.call_stage_override,
            self.has_active_call_video(),
            &self.state.active_room_id,
            self.rtc_state.active_room_id.as_deref(),
            is_voice_room,
        )
        .call_stage_visible
    }

    pub fn sync_video_viewport_visibility(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_call_stage_currently_visible() {
            let active_is_local = self
                .active_video_stream
                .as_ref()
                .is_some_and(is_local_preview_stream_key);
            if active_is_local {
                let needs_clear = {
                    let vp = self.video_viewport.read(cx);
                    vp.active_stream_key().is_some() || vp.has_retained_images()
                };
                if needs_clear {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.clear_stream(Some(window), cx);
                    });
                }
            } else {
                let needs_suspend = {
                    let vp = self.video_viewport.read(cx);
                    vp.active_stream_key().is_some() || vp.has_retained_images()
                };
                if needs_suspend {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.suspend_stream(Some(window), cx);
                    });
                }
            }
            self.sync_local_preview_backend_flag();
            self.report_main_viewport_state(cx);
            return;
        }

        if let Some(key) = self.active_video_stream.clone() {
            if self.popped_out_stream_key.as_ref() == Some(&key) {
                let needs_clear = {
                    let vp = self.video_viewport.read(cx);
                    vp.active_stream_key().is_some() || vp.has_retained_images()
                };
                if needs_clear {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.clear_stream(Some(window), cx);
                    });
                }
                self.sync_local_preview_backend_flag();
                self.report_main_viewport_state(cx);
                return;
            }
            if is_local_preview_stream_key(&key) && !self.local_preview.watching {
                self.sync_local_preview_backend_flag();
                self.report_main_viewport_state(cx);
                return;
            }
            let already_attached = self.video_viewport.read(cx).active_stream_key() == Some(&key);
            if !already_attached {
                let rx_opt = cx
                    .try_global::<ForegroundCoordinator>()
                    .and_then(|c| c.attached_video_streams.get(&key).cloned());
                if let Some(rx) = rx_opt {
                    self.video_viewport.update(cx, |vp, cx| {
                        vp.attach_stream(key, rx, Some(window), cx);
                    });
                }
            }
        }
        self.sync_local_preview_backend_flag();
        self.report_main_viewport_state(cx);
    }

    pub fn set_call_stage_expanded(
        &mut self,
        expanded: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.call_stage_override = if expanded {
            CallStageOverride::Expanded
        } else {
            CallStageOverride::Collapsed
        };
        if !expanded && self.stage_fullscreen {
            self.set_stage_fullscreen(false, window, cx);
            return;
        }
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn focus_active_call_stage(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(call_room_id) = self.rtc_state.active_room_id.clone() {
            if self.state.active_room_id != call_room_id {
                self.dispatch(CoreCommand::SelectRoom(call_room_id));
            }
        }
        self.call_stage_override = CallStageOverride::Expanded;
        self.sync_video_viewport_visibility(window, cx);
        cx.notify();
    }

    pub fn apply_rtc_state_snapshot(
        &mut self,
        next_rtc: Arc<UiRtcState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_active = self.rtc_state.connection.is_active();
        let is_active = next_rtc.connection.is_active();
        let was_sharing = self.rtc_state.active_screenshare.is_some();
        let is_sharing = next_rtc.active_screenshare.is_some();

        self.encoder_rack_form
            .coerce_for_hardware(&next_rtc.hardware);

        if should_auto_close_encoder_rack_on_screenshare_start(
            was_sharing,
            is_sharing,
            self.encoder_rack_open,
        ) {
            self.encoder_rack_open = false;
        }

        if !is_sharing {
            if was_sharing {
                tracing::info!("UI screenshare state reset after Stop Share");
            }
            let local_key = local_preview_stream_key();
            let active_stream_is_local = self
                .active_video_stream
                .as_ref()
                .is_some_and(is_local_preview_stream_key);
            let (viewport_stream_is_local, viewport_has_retained_images) = {
                let vp = self.video_viewport.read(cx);
                (
                    vp.active_stream_key()
                        .is_some_and(is_local_preview_stream_key),
                    vp.has_retained_images(),
                )
            };
            let has_available_local_stream = self.available_video_streams.contains(&local_key);

            if should_clear_local_preview_on_rtc_state(
                is_sharing,
                active_stream_is_local,
                viewport_stream_is_local,
                has_available_local_stream,
                self.local_preview.attached,
            ) {
                self.local_preview.on_detached();
                self.available_video_streams.retain(|k| k != &local_key);
                if active_stream_is_local {
                    self.active_video_stream = None;
                }
            } else if was_sharing {
                self.local_preview.close_context_menu();
            }

            if active_stream_is_local
                || viewport_stream_is_local
                || (self.active_video_stream.is_none() && viewport_has_retained_images)
            {
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }

        if !is_active {
            self.call_stage_override = CallStageOverride::Auto;
            self.outgoing_ringing_room_id = None;
            if self.stage_fullscreen {
                self.set_stage_fullscreen(false, window, cx);
            }
            if self.popped_out_stream_key.take().is_some() {
                let _ = close_popout_window_internally(cx);
            }
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.local_preview.on_detached();
            let has_stale_media = was_active
                || self.active_video_stream.is_some()
                || !self.available_video_streams.is_empty()
                || !self.soundboard_panel.active_pads.is_empty()
                || self.telemetry_hud_expanded
                || {
                    let vp = self.video_viewport.read(cx);
                    vp.has_retained_images() || vp.active_stream_key().is_some()
                };
            if has_stale_media {
                self.telemetry_hud_expanded = false;
                self.soundboard_panel.active_pads.clear();
                self.available_video_streams.clear();
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }
        if !should_show_dual_gpu_modal(&next_rtc.hardware, &next_rtc.graphics_prefs)
            && self.active_modal == Some(ActiveModal::DualGpuSetup)
        {
            self.active_modal = None;
        }
        self.screenshare_audio_warning
            .sync_with_rtc_state(&next_rtc);
        if is_sharing
            && self.rtc_state.local_screenshare_audio_active
                != next_rtc.local_screenshare_audio_active
        {
            self.encoder_rack_form.draft.include_system_audio =
                next_rtc.local_screenshare_audio_active;
        }
        if is_active && !next_rtc.participants.is_empty() {
            self.outgoing_ringing_room_id = None;
        }
        let was_drawer_collapsed = self.is_layout_b_chat_drawer_collapsed();
        self.rtc_state = next_rtc;
        self.telemetry_slot.clear();
        if !is_active {
            self.connection_health_pill.reset();
        }
        let now_drawer_collapsed = self.is_layout_b_chat_drawer_collapsed();
        if !was_drawer_collapsed && now_drawer_collapsed {
            self.cancel_auto_mark_room_read();
        } else if (was_drawer_collapsed && !now_drawer_collapsed) || (was_active && !is_active) {
            self.schedule_auto_mark_room_read(cx);
        }
        reconcile_participant_mixer_popover(
            &mut self.participant_mixer_popover,
            &self.rtc_state,
            self.state.auth.user_id(),
        );
        self.sync_ringtone_state(cx);
        if is_active {
            self.sync_video_viewport_visibility(window, cx);
        } else {
            self.sync_local_preview_backend_flag();
        }
        cx.notify();
    }

    pub fn pick_soundboard_audio_file(&mut self, cx: &mut Context<Self>) {
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select WAV, OGG/Opus, FLAC, or MP3 sound clip (<= 2 MiB)".into()),
        });
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let res = bg
                .spawn(async move {
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    if bytes.len() > MAX_SOUNDBOARD_UPLOAD_BYTES {
                        return Err(format!(
                            "Audio file exceeds 2 MiB limit ({} bytes).",
                            bytes.len()
                        ));
                    }
                    let mime_type = sniff_audio_mime(&bytes)
                        .ok_or_else(|| {
                            "Unsupported audio file (expected WAV, OGG/Opus, FLAC, or MP3)."
                                .to_owned()
                        })?
                        .to_owned();
                    validate_soundboard_audio_mime(&mime_type)?;
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("clip.wav")
                        .to_owned();
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(sanitize_stem_to_shortcode)
                        .unwrap_or_default();
                    Ok::<_, String>((
                        StagedSoundboardAudio {
                            filename,
                            mime_type,
                            bytes: Arc::from(bytes),
                        },
                        stem,
                    ))
                })
                .await;

            let _ = this.update(cx, |shell, cx| {
                match res {
                    Ok((staged, stem)) => {
                        shell.soundboard_panel.upload.staged_file = Some(staged);
                        shell.soundboard_panel.upload.upload_error = None;
                        if shell
                            .soundboard_panel
                            .shortcode_input
                            .read(cx)
                            .text()
                            .trim()
                            .is_empty()
                            && !stem.is_empty()
                        {
                            shell
                                .soundboard_panel
                                .shortcode_input
                                .update(cx, |inp, cx| inp.set_text(stem, cx));
                        }
                    }
                    Err(err) => {
                        shell.soundboard_panel.upload.upload_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn submit_soundboard_upload(&mut self, room_id: &str, cx: &mut Context<Self>) {
        let shortcode_raw = self
            .soundboard_panel
            .shortcode_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .soundboard_panel
            .upload
            .validate_and_begin_submit(room_id, &shortcode_raw)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn handle_soundboard_playback_started(
        &mut self,
        shortcode: String,
        sender_user_id: String,
        duration_ms: u64,
        cx: &mut Context<Self>,
    ) {
        self.soundboard_panel.next_flash_generation =
            self.soundboard_panel.next_flash_generation.wrapping_add(1);
        let generation = self.soundboard_panel.next_flash_generation;
        self.soundboard_panel.active_pads.insert(
            shortcode.clone(),
            ActivePadFlash {
                generation,
                sender_user_id,
            },
        );
        cx.notify();

        let timer_ms = duration_ms.clamp(250, 15_000);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(Duration::from_millis(timer_ms)).await;
            let _ = this.update(cx, |shell, cx| {
                let matches_gen = shell
                    .soundboard_panel
                    .active_pads
                    .get(&shortcode)
                    .is_some_and(|flash| flash.generation == generation);
                if matches_gen {
                    shell.soundboard_panel.active_pads.remove(&shortcode);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn handle_soundboard_error(&mut self, message: String, cx: &mut Context<Self>) {
        // Guard #3: record inline error without clearing `upload_open`, `staged_file`, or `shortcode_input`.
        self.soundboard_panel.upload.record_backend_error(message);
        cx.notify();
    }

    pub fn apply_rtc_telemetry(
        &mut self,
        telemetry: crate::rtc_bridge::UiCallTelemetry,
        cx: &mut Context<Self>,
    ) {
        let pill_changed = self.rtc_state.connection.is_active()
            && self.connection_health_pill.update(
                telemetry.rtt_ms,
                telemetry.packet_loss_pct,
                telemetry.freeze_count_delta,
                telemetry.bandwidth_limited,
            );
        let surface = TelemetrySurface::resolve(
            self.rtc_state.connection.is_active()
                || self.call_stage_override == CallStageOverride::Expanded
                || self.stage_fullscreen,
            self.telemetry_hud_expanded || self.voice_details_popover.is_some(),
        );
        if self
            .telemetry_slot
            .offer(&mut self.rtc_state, telemetry, surface)
            || pill_changed
        {
            cx.notify();
        }
    }

    pub fn apply_mic_meter(&mut self, meter: UiMicMeter, cx: &mut Context<Self>) {
        let prev = std::mem::replace(&mut self.mic_meter, meter);
        self.sync_mic_meter_streaming();
        let audio_tab_open = self.active_modal == Some(ActiveModal::Settings)
            && self.settings_tab == SettingsTab::Audio;
        if mic_meter_needs_repaint(
            &prev,
            &meter,
            self.rtc_state.connection.is_active(),
            audio_tab_open,
            self.main_window_hidden,
        ) {
            cx.notify();
        }
    }

    pub fn attach_remote_video_stream(
        &mut self,
        key: (String, String),
        frames: UiVideoFrameReceiver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.available_video_streams.contains(&key) {
            self.available_video_streams.push(key.clone());
        }
        let call_stage_visible = self.is_call_stage_currently_visible();
        let active_room_matches_call =
            self.rtc_state.active_room_id.as_deref() == Some(self.state.active_room_id.as_str());
        let action = decide_remote_video_attach(
            &key,
            self.active_video_stream.as_ref(),
            &self.available_video_streams,
            self.popped_out_stream_key.as_ref(),
            self.main_window_hidden,
            call_stage_visible,
        );
        match action {
            RemoteVideoAttachAction::AttachNow => {
                self.active_video_stream = Some(key.clone());
                self.video_viewport.update(cx, |vp, cx| {
                    vp.attach_stream(key.clone(), frames, Some(window), cx);
                });
                self.sync_local_preview_backend_flag();
                self.report_main_viewport_state(cx);
            }
            RemoteVideoAttachAction::DeferPoppedOut
            | RemoteVideoAttachAction::DeferWindowHidden
            | RemoteVideoAttachAction::DeferStageHidden => {
                self.active_video_stream = Some(key.clone());
                self.sync_video_viewport_visibility(window, cx);
            }
            RemoteVideoAttachAction::KeepExistingActiveStream => {}
        }
        tracing::info!(
            participant_id = %key.0,
            track_id = %key.1,
            active_video_stream = ?self.active_video_stream,
            attached = action.attached(),
            reason = action.reason(),
            main_window_hidden = self.main_window_hidden,
            call_stage_visible,
            call_stage_override = ?self.call_stage_override,
            layout = ?self.state.layout,
            active_room_matches_call,
            "UI remote video track attach decision"
        );
        cx.notify();
    }

    pub fn attach_local_screenshare_preview(
        &mut self,
        frames: UiVideoFrameReceiver,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key = local_preview_stream_key();
        self.local_preview.on_attached();
        if !self.available_video_streams.contains(&key) {
            self.available_video_streams.push(key.clone());
        }
        if self.active_video_stream.is_none() || self.active_video_stream.as_ref() == Some(&key) {
            self.active_video_stream = Some(key.clone());
            if self.popped_out_stream_key.as_ref() != Some(&key)
                && self.is_call_stage_currently_visible()
            {
                self.video_viewport.update(cx, |vp, cx| {
                    vp.attach_stream(key, frames, Some(window), cx);
                });
            } else {
                self.sync_video_viewport_visibility(window, cx);
            }
        }
        self.sync_local_preview_backend_flag();
        cx.notify();
    }

    pub fn detach_local_screenshare_preview(
        &mut self,
        fallback: Option<((String, String), UiVideoFrameReceiver)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let local_key = local_preview_stream_key();
        self.local_preview.on_detached();
        self.available_video_streams.retain(|k| k != &local_key);
        if self.active_video_stream.as_ref() == Some(&local_key) {
            if let Some((fb_key, fb_rx)) = fallback {
                self.active_video_stream = Some(fb_key.clone());
                self.attach_or_clear_viewport_for_visibility(fb_key, fb_rx, window, cx);
            } else {
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
            }
        }
        self.sync_local_preview_backend_flag();
        cx.notify();
    }

    pub fn detach_remote_video_stream(
        &mut self,
        key: &(String, String),
        fallback: Option<((String, String), UiVideoFrameReceiver)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.available_video_streams.retain(|k| k != key);
        let prev_active = self.active_video_stream.clone();
        let (attached, reason) = if self.active_video_stream.as_ref() == Some(key) {
            if self
                .remote_stream_context_menu
                .as_ref()
                .is_some_and(|m| m.participant_id == key.0)
            {
                self.remote_stream_context_menu = None;
                self.sync_fullscreen_chrome_timer(cx);
            }
            let usable_fallback = fallback.filter(|(fb_key, _)| {
                !is_local_preview_stream_key(fb_key) || self.local_preview.watching
            });
            if let Some((fb_key, fb_rx)) = usable_fallback {
                self.active_video_stream = Some(fb_key.clone());
                self.attach_or_clear_viewport_for_visibility(fb_key, fb_rx, window, cx);
                (
                    self.video_viewport.read(cx).active_stream_key().is_some(),
                    "detached_fallback",
                )
            } else {
                self.active_video_stream = None;
                self.video_viewport.update(cx, |vp, cx| {
                    vp.clear_stream(Some(window), cx);
                });
                (false, "detached_active")
            }
        } else {
            (
                self.video_viewport.read(cx).active_stream_key().is_some(),
                "detached_inactive",
            )
        };
        tracing::info!(
            participant_id = %key.0,
            track_id = %key.1,
            prev_active_video_stream = ?prev_active,
            active_video_stream = ?self.active_video_stream,
            attached,
            reason,
            "UI remote video track detach decision"
        );
        self.sync_local_preview_backend_flag();
        self.report_main_viewport_state(cx);
        cx.notify();
    }

    fn row_fingerprint_for(
        &self,
        item: &TimelineEventItem,
        grouping: TimelineRowGrouping,
        date_divider: Option<String>,
        show_unread_divider_before: bool,
        receipt_summary: Option<String>,
    ) -> TimelineRowFingerprint {
        let key = (item.room_id.clone(), item.event_id.clone());
        let is_editing = self.inline_edit_target.as_ref() == Some(&key);
        let is_confirming = self.pending_redact_target.as_ref() == Some(&key);
        let is_picker = self.reaction_picker_target.as_ref() == Some(&key);
        let preview_tag = self
            .private_image_assets
            .state_tag(&private_asset_key(&item.room_id, &item.event_id));
        let is_highlighted = self.highlighted_event_id.as_ref() == Some(&key);
        let is_pinned = self
            .state
            .room_pinned_for(&item.room_id)
            .is_some_and(|snap| snap.is_pinned(&item.event_id));
        TimelineRowFingerprint::from_item(item)
            .with_grouping(grouping)
            .with_date_divider(date_divider)
            .with_ui_flags(is_editing, is_confirming, is_picker, preview_tag)
            .with_read_state(show_unread_divider_before, receipt_summary)
            .with_highlight_and_pin(is_highlighted, is_pinned)
    }

    pub fn scroll_main_timeline_to_bottom(&mut self, cx: &mut Context<Self>) {
        let count = self.state.main_timeline_for_active_room().len();
        self.main_timeline_list.reset(count);
        self.main_timeline_scrolled_up = false;
        self.main_unread_while_scrolled = 0;
        cx.notify();
    }

    pub fn jump_to_unread_divider(&mut self, cx: &mut Context<Self>) -> bool {
        self.sync_timeline_lists();
        let active_room_id = self.state.active_room_id.clone();
        let unread_after = self
            .state
            .room_read_state_for(&active_room_id)
            .and_then(|rs| rs.unread_divider_after_event_id.as_deref());
        let items = self.state.main_timeline_for_active_room();
        if let Some(idx) = resolve_unread_divider_target_index(&items, unread_after) {
            self.main_timeline_list.scroll_to_reveal_item(idx);
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn sync_timeline_lists(&mut self) {
        let next_room_id = self.state.active_room_id.clone();
        let main_items = self.state.main_timeline_for_active_room();
        let main_dividers = compute_row_date_dividers(&main_items);
        let read_state = self.state.room_read_state_for(&next_room_id);
        let unread_after = read_state.and_then(|rs| rs.unread_divider_after_event_id.as_deref());
        let main_groupings = compute_row_groupings_with_dividers_and_unread(
            &main_items,
            &main_dividers,
            unread_after,
            false,
        );
        let mut next_main_fps = Vec::with_capacity(main_items.len());
        let mut prev_event_id: Option<&str> = None;
        for ((item, grouping), divider) in main_items
            .into_iter()
            .zip(main_groupings)
            .zip(main_dividers)
        {
            let show_unread = should_show_unread_divider_before(prev_event_id, unread_after);
            let receipt_summary = read_state
                .and_then(|rs| rs.receipts_by_event.get(&item.event_id))
                .and_then(|users| format_read_receipts_summary(users));
            prev_event_id = Some(item.event_id.as_str());
            next_main_fps.push(self.row_fingerprint_for(
                item,
                grouping,
                divider,
                show_unread,
                receipt_summary,
            ));
        }

        let room_changed = self.prev_main_room_id != next_room_id;
        let typing_now = Instant::now();
        let next_has_typing_strip = !next_room_id.is_empty()
            && !self.state.active_room().is_some_and(|r| r.is_invited)
            && format_typing_summary(self.state.active_typing_users_at(
                &next_room_id,
                typing_now,
                REMOTE_TYPING_EXPIRY_TTL,
            ))
            .is_some();
        let anchor = reconcile_timeline_scroll_anchor(
            room_changed,
            self.main_timeline_scrolled_up,
            self.main_unread_while_scrolled,
            &self.prev_main_fps,
            &next_main_fps,
            self.prev_main_has_typing_strip,
            next_has_typing_strip,
            self.state.auth.user_id(),
        );
        self.main_timeline_scrolled_up = anchor.scrolled_up;
        self.main_unread_while_scrolled = anchor.unread_while_scrolled;

        for op in compute_timeline_sync_ops(
            &self.prev_main_room_id,
            &next_room_id,
            &self.prev_main_fps,
            &next_main_fps,
        ) {
            match op {
                TimelineSyncOp::Reset(count) => self.main_timeline_list.reset(count),
                TimelineSyncOp::Splice { range, new_count } => {
                    self.main_timeline_list.splice(range, new_count)
                }
            }
        }
        if !room_changed
            && anchor.action == TimelineScrollAnchorAction::PinToBottom
            && !next_main_fps.is_empty()
        {
            self.main_timeline_list
                .scroll_to_reveal_item(next_main_fps.len() - 1);
        }
        self.prev_main_room_id = next_room_id.clone();
        self.prev_main_fps = next_main_fps;
        self.prev_main_has_typing_strip = next_has_typing_strip;

        let next_thread_scope_id = format!(
            "{}::{}",
            next_room_id,
            self.state.active_thread_root_id.as_deref().unwrap_or("")
        );
        let thread_items = self.state.thread_timeline_for_active_room();
        let thread_dividers = compute_row_date_dividers(&thread_items);
        let thread_groupings =
            compute_row_groupings_with_dividers(&thread_items, &thread_dividers, true);
        let next_thread_fps: Vec<TimelineRowFingerprint> = thread_items
            .into_iter()
            .zip(thread_groupings)
            .zip(thread_dividers)
            .map(|((item, grouping), divider)| {
                self.row_fingerprint_for(item, grouping, divider, false, None)
            })
            .collect();
        for op in compute_timeline_sync_ops(
            &self.prev_thread_scope_id,
            &next_thread_scope_id,
            &self.prev_thread_fps,
            &next_thread_fps,
        ) {
            match op {
                TimelineSyncOp::Reset(count) => self.thread_timeline_list.reset(count),
                TimelineSyncOp::Splice { range, new_count } => {
                    self.thread_timeline_list.splice(range, new_count)
                }
            }
        }
        self.prev_thread_scope_id = next_thread_scope_id;
        self.prev_thread_fps = next_thread_fps;
    }

    fn clear_sensitive_recovery_inputs(&mut self, cx: &mut Context<Self>) {
        self.recovery_key_revealed = false;
        self.recovery_reset_confirm.cancel();
        self.recovery_key_input.update(cx, |inp, cx| {
            inp.set_masked(true, cx);
            inp.clear(cx);
        });
    }

    pub fn apply_state_snapshot(
        &mut self,
        next_state: Arc<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let was_logged_in = matches!(self.state.auth, AuthState::LoggedIn(_));
        let is_logged_in = matches!(next_state.auth, AuthState::LoggedIn(_));
        let private_cache_wiped = (self.state.cache_stats.private_ram_bytes_used > 0
            && next_state.cache_stats.private_ram_bytes_used == 0)
            || (self.state.cache_stats.private_disk_bytes_used > 0
                && next_state.cache_stats.private_disk_bytes_used == 0);

        let space_changed = self.state.active_space_id != next_state.active_space_id;
        let room_changed = self.state.active_room_id != next_state.active_room_id;
        let logging_out = was_logged_in && !is_logged_in;
        let prev_incoming_event_id = self
            .state
            .incoming_call
            .as_ref()
            .map(|i| i.event_id.clone());
        let thread_opened = next_state.active_thread_root_id.is_some()
            && self.state.active_thread_root_id != next_state.active_thread_root_id;
        let layout_changed = self.state.layout != next_state.layout;
        if room_changed || logging_out {
            // Flush to the room recorded in the pending snapshot before swapping state.
            self.flush_main_room_draft();
        }
        if thread_opened {
            self.members_panel_open = false;
            self.search_panel_open = false;
            self.search_jump_notice = None;
            self.members_invite_open = false;
            self.members_invite_error = None;
            self.member_action_popover = None;
        }
        if room_changed {
            self.local_typing_room_id = None;
            self.last_typing_sent_at = None;
            self.typing_idle.cancel();
            self.composer_error_notice = None;
            self.main_mention_autocomplete = AutocompleteState::default();
            self.inline_edit_target = None;
            self.pending_redact_target = None;
            self.reaction_picker_target = None;
            self.member_action_popover = None;
            self.pinned_popover = None;
            self.highlighted_event_id = None;
            self.highlight_generation = self.highlight_generation.wrapping_add(1);
            self.search_jump_notice = None;
            self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
            self.search_input.update(cx, |inp, cx| inp.clear(cx));
            if self.state.room_search.is_some() || next_state.room_search.is_some() {
                self.dispatch(CoreCommand::ClearRoomSearch);
            }
            self.members_invite_error = None;
            self.member_moderation_reason_input
                .update(cx, |inp, cx| inp.clear(cx));
            if next_state.active_room_id.trim().is_empty() {
                self.members_panel_open = false;
                self.members_invite_open = false;
                self.search_panel_open = false;
            }
            if self.rtc_state.connection.is_active()
                && self.rtc_state.active_room_id.as_deref()
                    != Some(next_state.active_room_id.as_str())
                && next_state.layout != LayoutMode::LayoutB
            {
                self.call_stage_override = CallStageOverride::Auto;
            }
        }

        // 1 & 2. Reconcile main and thread timeline virtualization (handled cleanly after `self.state` swaps,
        // or swap `self.state` first while keeping `was_logged_in` / `private_cache_wiped` flags).
        // Keep verification & placeholder updates aligned before calling `sync_timeline_lists`.
        if let Some(ref ver) = next_state.active_verification {
            let is_non_terminal = !matches!(
                ver.phase,
                VerificationPhase::Done | VerificationPhase::Cancelled { .. }
            );
            if self.last_seen_verification_flow_id.as_deref() != Some(ver.flow_id.as_str()) {
                self.last_seen_verification_flow_id = Some(ver.flow_id.clone());
                self.verification_form.force_new_flow = false;
                if is_logged_in && is_non_terminal {
                    self.active_modal = Some(ActiveModal::Verification);
                }
            }
        } else {
            self.last_seen_verification_flow_id = None;
        }

        if let Some(room) = next_state.active_room() {
            let ph = format!("Message #{}...", room.name);
            self.composer_input
                .update(cx, |input, cx| input.set_placeholder(ph, cx));
        }

        let was_drawer_collapsed = self.is_layout_b_chat_drawer_collapsed();
        self.error_toast
            .sync_with_last_error(next_state.last_error.as_deref());
        self.state = next_state;
        let now_drawer_collapsed = self.is_layout_b_chat_drawer_collapsed();
        let (next_auto_read_gen, auto_read_transition) = reconcile_auto_read_generation(
            self.auto_read_generation,
            !was_drawer_collapsed,
            !now_drawer_collapsed,
        );
        self.auto_read_generation = next_auto_read_gen;
        let should_flush_after_drawer_open = auto_read_transition == AutoReadTransition::Schedule;

        if !is_logged_in {
            self.recent_nav_history.clear();
            self.outgoing_ringing_room_id = None;
            self.call_stage_override = CallStageOverride::Auto;
            if self.stage_fullscreen {
                self.set_stage_fullscreen(false, window, cx);
            }
        } else {
            if space_changed && !self.state.active_space_id.trim().is_empty() {
                self.recent_nav_history
                    .record_space(&self.state.active_space_id);
            }
            if room_changed && !self.state.active_room_id.trim().is_empty() {
                self.recent_nav_history
                    .record_room(&self.state.active_room_id);
            }
            if let Some(inc) = self.state.incoming_call.clone() {
                if prev_incoming_event_id.as_deref() != Some(inc.event_id.as_str()) {
                    self.schedule_incoming_call_expiry_timer(
                        inc.event_id,
                        inc.room_id,
                        inc.expires_at_ms,
                        cx,
                    );
                }
            }
        }
        self.sync_ringtone_state(cx);

        let active_room_id_after = self.state.active_room_id.clone();
        let current_composer_text = self.composer_input.read(cx).text().to_owned();
        if let Some((draft_body, draft_reply)) = decide_draft_hydration(
            room_changed,
            &active_room_id_after,
            self.state.room_draft_for(&active_room_id_after),
            &current_composer_text,
            self.state.active_reply_to_id.as_deref(),
            self.draft_sync.is_room_hydrated(&active_room_id_after),
        ) {
            if current_composer_text != draft_body {
                let body_for_input = draft_body.clone();
                self.composer_input
                    .update(cx, |input, cx| input.set_text_silent(body_for_input, cx));
            }
            if draft_reply != self.state.active_reply_to_id
                && (!room_changed || draft_reply.is_some())
            {
                self.dispatch(CoreCommand::SetReplyTarget(draft_reply.clone()));
            }
            self.draft_sync.mark_room_hydrated(&active_room_id_after);
            self.draft_sync
                .record_synced(&active_room_id_after, draft_body, draft_reply);
        } else if room_changed {
            self.draft_sync.mark_room_hydrated(&active_room_id_after);
        }
        reconcile_room_leave_ui_state(
            &mut self.room_header_actions_menu,
            &mut self.sidebar_room_context_menu,
            &self.state,
            room_changed,
        );
        if let Some(ref menu) = self.space_header_actions_menu {
            let menu_space_id = menu.space_id.as_str();
            let valid = self.state.active_space_id == menu_space_id
                && self
                    .state
                    .spaces
                    .iter()
                    .any(|s| s.id == menu_space_id && !s.is_synthetic_dm_bucket);
            if !valid {
                self.space_header_actions_menu = None;
            }
        }
        if self.active_modal == Some(ActiveModal::SpaceInvite) {
            let target_space_id = self.space_invite_form.logic.space_id.clone();
            let space_still_exists = !target_space_id.is_empty()
                && target_space_id != SYNTHETIC_DM_SPACE_ID
                && self
                    .state
                    .spaces
                    .iter()
                    .any(|s| s.id == target_space_id && !s.is_synthetic_dm_bucket);
            if !space_still_exists {
                self.space_invite_form.reset(cx);
                self.active_modal = None;
                self.restore_workspace_focus(window, cx);
            } else {
                self.space_invite_form
                    .logic
                    .reconcile_with_state(&self.state);
            }
        }
        if self.active_modal == Some(ActiveModal::SpaceSettings) {
            let target_space_id = self.space_settings_form.logic.space_id.clone();
            let space_still_exists = !target_space_id.is_empty()
                && target_space_id != SYNTHETIC_DM_SPACE_ID
                && self
                    .state
                    .spaces
                    .iter()
                    .any(|s| s.id == target_space_id && !s.is_synthetic_dm_bucket);
            if !space_still_exists {
                self.space_settings_form.reset(cx);
                self.active_modal = None;
                self.restore_workspace_focus(window, cx);
            } else if let Some(snapshot) = self.state.space_settings_for(&target_space_id).cloned()
            {
                self.space_settings_form
                    .hydrate_from_snapshot(&snapshot, cx);
            }
        }
        if self.active_modal == Some(ActiveModal::RoomSettings) {
            let target_room_id = self.room_settings_form.logic.room_id.clone();
            let room_still_joined = !target_room_id.is_empty()
                && self
                    .state
                    .rooms
                    .iter()
                    .any(|r| r.id == target_room_id && !r.is_invited);
            if !room_still_joined {
                self.room_settings_form.reset(cx);
                self.active_modal = None;
                self.restore_workspace_focus(window, cx);
            } else if let Some(snapshot) = self.state.room_settings_for(&target_room_id).cloned() {
                let room = self.state.rooms.iter().find(|r| r.id == target_room_id);
                let fallback_space_id =
                    RoomSettingsFormState::default_parent_space_id(room, &self.state.spaces);
                self.room_settings_form
                    .hydrate_from_snapshot(&snapshot, &fallback_space_id, cx);
            }
        }
        if self.active_modal == Some(ActiveModal::Settings)
            && self.settings_tab == SettingsTab::Account
        {
            if let Some(profile) = self.state.account_profile.clone() {
                self.account_settings_form
                    .hydrate_from_profile(&profile, cx);
            }
        }
        if should_refetch_members_on_room_switch(
            room_changed,
            self.members_panel_open,
            &self.state.active_room_id,
        ) {
            self.dispatch(CoreCommand::FetchRoomMembers {
                room_id: self.state.active_room_id.clone(),
            });
        }
        if let Some(pinned_room_id) =
            should_lazy_fetch_pinned_on_room_switch(&self.state, room_changed)
        {
            self.dispatch(CoreCommand::FetchPinnedMessages {
                room_id: pinned_room_id,
            });
        }
        if room_changed || layout_changed {
            self.sync_video_viewport_visibility(window, cx);
        }
        if private_cache_wiped {
            self.private_image_assets.clear_all(Some(window), cx);
            self.drop_lightbox_state(Some(window), cx);
        } else if room_changed {
            let active_prefix = if self.state.active_room_id.trim().is_empty() {
                None
            } else {
                Some(format!("{}\u{001F}", self.state.active_room_id))
            };
            self.private_image_assets.evict_where(
                |key| match active_prefix.as_deref() {
                    Some(prefix) => !key.starts_with(prefix),
                    None => true,
                },
                Some(window),
                cx,
            );
            self.drop_lightbox_state(Some(window), cx);
        }
        self.sync_timeline_lists();
        if should_flush_after_drawer_open || !now_drawer_collapsed {
            self.schedule_auto_mark_room_read(cx);
        }
        if !self.state.active_room_id.trim().is_empty()
            && !self.state.active_room().is_some_and(|r| r.is_invited)
            && self
                .state
                .room_members_for(&self.state.active_room_id)
                .is_none()
            && self
                .avatar_members_fetched_rooms
                .insert(self.state.active_room_id.clone())
        {
            self.dispatch(CoreCommand::FetchRoomMembers {
                room_id: self.state.active_room_id.clone(),
            });
        }

        let resolved_sb = self.state.resolved_soundboard_for_active_room();
        if self
            .soundboard_panel
            .upload
            .reconcile_uploaded(&resolved_sb.clips)
        {
            self.soundboard_panel
                .shortcode_input
                .update(cx, |inp, cx| inp.set_text(String::new(), cx));
        }

        // 5. Auth transition focus management & secret scrubbing
        if !matches!(self.state.auth, AuthState::AwaitingOAuthBrowser { .. }) {
            self.login_form.oauth_url_copied = false;
        }
        if !was_logged_in && is_logged_in {
            self.login_form.clear_sensitive(cx);
            if self.active_modal.is_none() {
                self.composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
        } else if was_logged_in && !is_logged_in {
            self.login_form.bootstrap.mark_session_cleared();
            self.login_form.confirm_reset_store = false;
            self.login_form.oauth_url_copied = false;
            self.active_modal = None;
            self.dm_modal_form.reset(cx);
            self.create_space_form.reset(cx);
            self.space_invite_form.reset(cx);
            self.space_settings_form.reset(cx);
            self.space_header_actions_menu = None;
            self.room_settings_form.reset(cx);
            self.user_profile_target = None;
            self.recovery_reset_confirm.cancel();
            self.emoji_picker.open_target = None;
            self.inline_edit_target = None;
            self.pending_redact_target = None;
            self.reaction_picker_target = None;
            self.main_autocomplete = AutocompleteState::default();
            self.main_mention_autocomplete = AutocompleteState::default();
            self.thread_autocomplete = AutocompleteState::default();
            self.mention_members_fetched_rooms.clear();
            self.avatar_members_fetched_rooms.clear();
            self.auto_read_generation = self.auto_read_generation.wrapping_add(1);
            self.auto_read_last_dispatched = None;
            self.local_typing_room_id = None;
            self.last_typing_sent_at = None;
            self.typing_idle.cancel();
            self.attachment_downloads.clear();
            self.pending_attachment_saves.clear();
            self.in_flight_attachment_saves.clear();
            self.pending_audio_play = None;
            self.active_audio_playback = None;
            self.audio_playback_error = None;
            self.desktop_error_notice = None;
            self.composer_error_notice = None;
            self.staged_attachments.clear_all();
            self.pending_stage_room_id = None;
            if self.voice_note_recorder.is_recording() {
                self.dispatch_desktop(DesktopCommand::CancelVoiceNoteRecording);
            }
            self.voice_note_recorder.reset();
            self.cancel_main_room_draft();
            self.draft_sync.reset();
            self.composer_input
                .update(cx, |inp, cx| inp.set_text_silent(String::new(), cx));
            self.copied_feedback_key = None;
            self.copied_feedback_generation = self.copied_feedback_generation.wrapping_add(1);
            self.dispatch_desktop(DesktopCommand::StopAudioAttachment);
            self.soundboard_panel.active_pads.clear();
            self.soundboard_panel.upload.reset_and_close();
            self.soundboard_panel_open = false;
            self.search_panel_open = false;
            self.search_jump_notice = None;
            self.search_debounce_generation = self.search_debounce_generation.wrapping_add(1);
            self.pinned_popover = None;
            self.highlighted_event_id = None;
            self.highlight_generation = self.highlight_generation.wrapping_add(1);
            self.search_input.update(cx, |inp, cx| inp.clear(cx));
            self.room_modal_form.reset(cx);
            self.clear_gpu_resources(Some(window), cx);
            self.login_form.focus_initial(window, cx);
        }

        let typing_now = Instant::now();
        let has_live_typing = self.state.typing_users.iter().any(|(room_id, _)| {
            !self
                .state
                .active_typing_users_at(room_id, typing_now, REMOTE_TYPING_EXPIRY_TTL)
                .is_empty()
        });
        if has_live_typing {
            self.typing_expiry_generation = self.typing_expiry_generation.wrapping_add(1);
            let generation = self.typing_expiry_generation;
            let bg = cx.background_executor().clone();
            cx.spawn(async move |this, cx| {
                bg.timer(REMOTE_TYPING_EXPIRY_TTL).await;
                let _ = this.update(cx, |shell, cx| {
                    if shell.typing_expiry_generation == generation
                        && shell
                            .state
                            .has_expired_typing_users(Instant::now(), REMOTE_TYPING_EXPIRY_TTL)
                    {
                        cx.notify();
                    }
                });
            })
            .detach();
        }

        cx.notify();
    }

    pub fn restore_workspace_focus(&self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            self.login_form.focus_initial(window, cx);
        } else if self.state.active_thread_root_id.is_some() {
            self.thread_composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else if !self.state.active_room_id.is_empty() {
            self.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            window.focus(&self.focus_handle, cx);
        }
    }

    pub fn open_user_profile(
        &mut self,
        user_id: String,
        preferred_display_name: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if user_id.trim().is_empty() {
            return;
        }
        self.emoji_picker.open_target = None;
        self.reaction_picker_target = None;
        self.user_profile_target = Some(UserProfileTarget::from_state(
            &self.state,
            user_id,
            preferred_display_name,
        ));
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn close_user_profile(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.user_profile_target.take().is_some() {
            self.restore_workspace_focus(window, cx);
            cx.notify();
        }
    }

    pub fn start_verification_for_user(
        &mut self,
        user_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.verification_form.force_new_flow = true;
        self.verification_form
            .target_user_input
            .update(cx, |inp, cx| inp.set_text(user_id, cx));
        self.verification_form
            .target_device_input
            .update(cx, |inp, cx| inp.clear(cx));
        self.active_modal = Some(ActiveModal::Verification);
        self.verification_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn toggle_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.active_modal == Some(ActiveModal::Settings) {
            self.close_modal(window, cx);
        } else {
            self.user_profile_target = None;
            self.emoji_picker.open_target = None;
            self.active_modal = Some(ActiveModal::Settings);
            if self.settings_tab == SettingsTab::Account {
                self.on_enter_account_settings_tab(cx);
            } else if self.settings_tab == SettingsTab::Security {
                self.on_enter_security_settings_tab(cx);
            }
            self.on_enter_settings_tab_runtime_encoders(self.settings_tab);
            self.sync_mic_meter_streaming();
            window.focus(&self.focus_handle, cx);
            cx.notify();
        }
    }

    pub fn open_settings_tab(
        &mut self,
        tab: SettingsTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.settings_tab = tab;
        self.active_modal = Some(ActiveModal::Settings);
        if tab == SettingsTab::Account {
            self.on_enter_account_settings_tab(cx);
        } else if tab == SettingsTab::Security {
            self.on_enter_security_settings_tab(cx);
        }
        self.on_enter_settings_tab_runtime_encoders(tab);
        self.sync_mic_meter_streaming();
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    /// Requests the host's deferred runtime encoder probe when `tab` lists encoders.
    pub fn on_enter_settings_tab_runtime_encoders(&self, tab: SettingsTab) {
        if tab.needs_runtime_encoders() {
            self.dispatch_rtc(RtcViewCommand::ProbeRuntimeEncoders);
        }
    }

    pub fn on_enter_account_settings_tab(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        if let Some(profile) = self.state.account_profile.clone() {
            self.account_settings_form
                .hydrate_from_profile(&profile, cx);
        }
        self.dispatch(CoreCommand::FetchAccountProfile);
        self.dispatch(CoreCommand::FetchAccountDevices);
        self.dispatch(CoreCommand::FetchIgnoredUsers);
    }

    pub fn on_enter_security_settings_tab(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.recovery_reset_confirm.cancel();
        self.dispatch(CoreCommand::FetchEncryptionRecoveryState);
        cx.notify();
    }

    pub fn submit_own_display_name(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .account_settings_form
            .display_name_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .account_settings_form
            .profile
            .prepare_save_display_name(&raw)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn pick_own_avatar(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select account avatar image (PNG, JPEG, or WebP)".into()),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let file_path = path.to_string_lossy().into_owned();

            let _ = this.update(cx, |shell, cx| {
                if !matches!(shell.state.auth, AuthState::LoggedIn(_)) {
                    return;
                }
                shell.dispatch(CoreCommand::UpdateOwnAvatar { file_path });
                shell.account_settings_form.profile.avatar_notice =
                    Some("Avatar update sent.".to_owned());
                cx.notify();
            });
        })
        .detach();
    }

    pub fn arm_device_revoke(
        &mut self,
        device: AccountDeviceItem,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.account_settings_form.clear_revoke_password(cx);
        if self
            .account_settings_form
            .device_revoke
            .arm(&device)
            .is_ok()
        {
            let focus = self
                .account_settings_form
                .revoke_password_input
                .read(cx)
                .focus_handle(cx);
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    pub fn cancel_device_revoke(&mut self, cx: &mut Context<Self>) {
        self.account_settings_form.cancel_device_revoke(cx);
        cx.notify();
    }

    pub fn confirm_device_revoke(&mut self, cx: &mut Context<Self>) {
        let raw_password = self
            .account_settings_form
            .revoke_password_input
            .read(cx)
            .text()
            .to_owned();
        let res = self
            .account_settings_form
            .device_revoke
            .confirm_command(&raw_password);
        self.account_settings_form.clear_revoke_password(cx);
        if let Ok(cmd) = res {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_ignore_user(&mut self, cx: &mut Context<Self>) {
        let raw = self
            .account_settings_form
            .ignore_user_input
            .read(cx)
            .text()
            .to_owned();
        match validate_ignore_user_input(&raw, self.state.auth.user_id(), &self.state.ignored_users)
        {
            Ok(user_id) => {
                self.account_settings_form
                    .ignore_user_input
                    .update(cx, |inp, cx| inp.clear(cx));
                self.account_settings_form.ignore_user_error = None;
                self.account_settings_form.ignore_user_notice =
                    Some(format!("Ignoring {user_id}."));
                self.dispatch(CoreCommand::IgnoreUser { user_id });
            }
            Err(err) => {
                self.account_settings_form.ignore_user_error = Some(err);
                self.account_settings_form.ignore_user_notice = None;
            }
        }
        cx.notify();
    }

    pub fn toggle_quick_jump(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        if self.active_modal == Some(ActiveModal::QuickJump) {
            self.close_modal(window, cx);
        } else {
            self.cleanup_modal_on_close(cx);
            self.sidebar_room_context_menu = None;
            self.room_header_actions_menu = None;
            self.space_header_actions_menu = None;
            self.voice_details_popover = None;
            self.participant_mixer_popover = None;
            self.local_preview.close_context_menu();
            self.member_action_popover = None;
            self.pinned_popover = None;
            self.user_profile_target = None;
            self.emoji_picker.open_target = None;
            self.reaction_picker_target = None;
            self.active_modal = Some(ActiveModal::QuickJump);
            self.sync_mic_meter_streaming();
            self.quick_jump_selected_idx = 0;
            self.quick_jump_input.update(cx, |input, cx| {
                input.clear(cx);
                input.focus(window, cx);
            });
            cx.notify();
        }
    }

    pub fn quick_jump_live_voice_call(&self) -> Option<(&str, usize)> {
        if !self.rtc_state.connection.is_active() {
            return None;
        }
        let room_id = self.rtc_state.active_room_id.as_deref()?;
        let own_uid = self.state.auth.user_id();
        let local_name = own_uid
            .and_then(|uid| {
                self.state
                    .known_display_name_for_sender(room_id, uid)
                    .or_else(|| Some(mxid_localpart(uid).to_owned()))
            })
            .unwrap_or_else(|| "You".to_owned());
        let count = collect_call_participants(
            room_id,
            &self.rtc_state,
            own_uid,
            &local_name,
            self.mic_meter.gate_open,
        )
        .len();
        Some((room_id, count))
    }

    pub fn ranked_quick_jump_targets(&self, cx: &Context<Self>) -> Vec<QuickSwitcherItem> {
        let query = self.quick_jump_input.read(cx).text();
        rank_quick_switcher_targets(
            &self.state,
            query,
            &self.recent_nav_history,
            self.quick_jump_live_voice_call(),
        )
    }

    pub fn quick_jump_move_next(&mut self, cx: &mut Context<Self>) {
        let count = self.ranked_quick_jump_targets(cx).len();
        self.quick_jump_selected_idx =
            quick_switcher_move_next(self.quick_jump_selected_idx, count);
        cx.notify();
    }

    pub fn quick_jump_move_prev(&mut self, cx: &mut Context<Self>) {
        let count = self.ranked_quick_jump_targets(cx).len();
        self.quick_jump_selected_idx =
            quick_switcher_move_prev(self.quick_jump_selected_idx, count);
        cx.notify();
    }

    pub fn submit_quick_jump_selection(
        &mut self,
        join_voice: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let candidates = self.ranked_quick_jump_targets(cx);
        let idx = quick_switcher_clamp_index(self.quick_jump_selected_idx, candidates.len());
        if let Some(chosen) = candidates.get(idx).cloned() {
            self.activate_quick_jump_target(chosen, join_voice, window, cx);
        }
    }

    pub fn open_verification(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.active_modal = Some(ActiveModal::Verification);
        if self.state.active_verification.is_some() {
            self.verification_form.force_new_flow = false;
        } else {
            self.verification_form.focus_initial(window, cx);
        }
        cx.notify();
    }

    pub fn request_device_verification_and_open_modal(
        &mut self,
        cmd: CoreCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.account_settings_form.cancel_device_revoke(cx);
        self.clear_sensitive_recovery_inputs(cx);
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.verification_form.force_new_flow = false;
        let is_self_request = matches!(
            &cmd,
            CoreCommand::RequestDeviceVerification { device_id, .. }
                if device_id.trim().is_empty()
        );
        let active_non_terminal_self = self.state.active_verification.as_ref().is_some_and(|ver| {
            ver.is_self_verification
                && !matches!(
                    ver.phase,
                    VerificationPhase::Done | VerificationPhase::Cancelled { .. }
                )
        });
        if !(is_self_request && active_non_terminal_self) {
            if self.state.active_verification.as_ref().is_some_and(|ver| {
                matches!(
                    ver.phase,
                    VerificationPhase::Done | VerificationPhase::Cancelled { .. }
                )
            }) {
                self.dispatch(CoreCommand::ClearActiveVerification);
            }
            self.dispatch(cmd);
        }
        self.active_modal = Some(ActiveModal::Verification);
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn open_pack_manager(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.pack_manager_form.validation_error = None;
        self.active_modal = Some(ActiveModal::PackManager);
        self.pack_manager_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn open_room_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.room_modal_form.validation_error = None;
        self.active_modal = Some(ActiveModal::RoomManager);
        self.room_modal_form.focus_active_tab(window, cx);
        cx.notify();
    }

    pub fn submit_create_room_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name_raw = self
            .room_modal_form
            .room_name_input
            .read(cx)
            .text()
            .to_owned();
        let invites_raw = self
            .room_modal_form
            .invites_input
            .read(cx)
            .text()
            .to_owned();
        let (name, invite_user_ids) = match validate_create_room_form(&name_raw, &invites_raw) {
            Ok(valid) => valid,
            Err(err) => {
                self.room_modal_form.validation_error = Some(err);
                cx.notify();
                return;
            }
        };
        let parent_space_id = self
            .state
            .active_space()
            .filter(|s| !s.is_synthetic_dm_bucket)
            .map(|s| s.id.clone());
        let encrypted = self.room_modal_form.encrypted;
        let kind = self.room_modal_form.kind;
        self.dispatch(CoreCommand::CreateRoom {
            name,
            topic: None,
            parent_space_id,
            kind,
            encrypted,
            is_direct: false,
            invite_user_ids,
        });
        self.room_modal_form.reset(cx);
        self.close_modal(window, cx);
    }

    pub fn submit_join_room_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self
            .room_modal_form
            .join_target_input
            .read(cx)
            .text()
            .to_owned();
        let room_id = match validate_join_room_target(&raw) {
            Ok(target) => target,
            Err(err) => {
                self.room_modal_form.validation_error = Some(err);
                cx.notify();
                return;
            }
        };
        self.dispatch(CoreCommand::JoinRoom { room_id });
        self.room_modal_form.reset(cx);
        self.close_modal(window, cx);
    }

    pub fn open_dm_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.dm_modal_form.logic.validation_error = None;
        self.active_modal = Some(ActiveModal::DirectMessage);
        self.dm_modal_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn submit_dm_search(&mut self, cx: &mut Context<Self>) {
        let raw = self.dm_modal_form.query_input.read(cx).text().to_owned();
        if let Ok(cmd) = self.dm_modal_form.logic.prepare_search(&raw) {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_dm_direct_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.dm_modal_form.query_input.read(cx).text().to_owned();
        match self.dm_modal_form.logic.prepare_start_dm(&raw) {
            Ok(cmd) => {
                self.dispatch(cmd);
                self.dm_modal_form.reset(cx);
                self.close_modal(window, cx);
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn submit_dm_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self.dm_modal_form.query_input.read(cx).text().to_owned();
        match self.dm_modal_form.logic.prepare_enter_submit(&raw) {
            Ok(cmd) => {
                let starts_dm = matches!(cmd, CoreCommand::StartDirectMessage { .. });
                self.dispatch(cmd);
                if starts_dm {
                    self.dm_modal_form.reset(cx);
                    self.close_modal(window, cx);
                } else {
                    cx.notify();
                }
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn start_dm_with_user_id(
        &mut self,
        user_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match self.dm_modal_form.logic.prepare_start_dm(&user_id) {
            Ok(cmd) => {
                self.dispatch(cmd);
                self.dm_modal_form.reset(cx);
                self.close_modal(window, cx);
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn open_create_space_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;
        self.create_space_form.reset(cx);
        self.active_modal = Some(ActiveModal::CreateSpace);
        self.create_space_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn submit_create_space_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name_raw = self.create_space_form.name_input.read(cx).text().to_owned();
        let topic_raw = self
            .create_space_form
            .topic_input
            .read(cx)
            .text()
            .to_owned();
        let invites_raw = self
            .create_space_form
            .invites_input
            .read(cx)
            .text()
            .to_owned();
        match validate_create_space_form(&name_raw, &topic_raw, &invites_raw) {
            Ok(cmd) => {
                self.dispatch(cmd);
                self.close_modal(window, cx);
            }
            Err(err) => {
                self.create_space_form.logic.create_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn submit_join_space_form(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let raw = self
            .create_space_form
            .join_target_input
            .read(cx)
            .text()
            .to_owned();
        match validate_join_space_input(&raw) {
            Ok(validated) => {
                self.dispatch(CoreCommand::JoinRoom {
                    room_id: validated.dispatch_target,
                });
                self.close_modal(window, cx);
            }
            Err(err) => {
                self.create_space_form.logic.join_error = Some(err);
                cx.notify();
            }
        }
    }

    pub fn open_space_invite_modal(
        &mut self,
        space_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        let trimmed = space_id.trim().to_owned();
        if trimmed.is_empty() || trimmed == SYNTHETIC_DM_SPACE_ID {
            return;
        }
        let Some(space) = self
            .state
            .spaces
            .iter()
            .find(|s| s.id == trimmed && !s.is_synthetic_dm_bucket)
            .cloned()
        else {
            return;
        };
        let has_cached_members = self.state.room_members_for(&trimmed).is_some();

        self.space_header_actions_menu = None;
        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;

        let should_fetch = self.space_invite_form.logic.open_for_space(
            trimmed.clone(),
            space.name,
            has_cached_members,
        );
        self.space_invite_form
            .search_input
            .update(cx, |input, cx| input.clear(cx));
        self.active_modal = Some(ActiveModal::SpaceInvite);
        self.space_invite_form.focus_search(window, cx);
        if should_fetch {
            self.dispatch(CoreCommand::FetchRoomMembers { room_id: trimmed });
        }
        cx.notify();
    }

    pub fn invite_user_to_active_space(
        &mut self,
        user_id: String,
        display_name: String,
        cx: &mut Context<Self>,
    ) {
        let space_id = self.space_invite_form.logic.space_id.clone();
        let can_invite = can_invite_to_space(self.state.room_members_for(&space_id));
        if let Ok(cmd) =
            self.space_invite_form
                .logic
                .prepare_invite(&user_id, &display_name, can_invite)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_space_invite_query_enter(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_invite_form.logic.space_id.clone();
        if space_id.is_empty() {
            return;
        }
        let query = self
            .space_invite_form
            .search_input
            .read(cx)
            .text()
            .to_owned();
        let candidates = self.state.known_space_invite_candidates(&space_id, &query);
        if let Some(mxid) =
            resolve_space_invite_manual_mxid(&self.state, &space_id, &query, &candidates)
        {
            self.invite_user_to_active_space(mxid.clone(), mxid, cx);
            return;
        }
        if !query.trim().is_empty() && candidates.len() == 1 {
            let cand = &candidates[0];
            self.invite_user_to_active_space(cand.user_id.clone(), cand.display_name.clone(), cx);
        }
    }

    pub fn open_space_settings_modal(
        &mut self,
        space_id: String,
        initial_tab: SpaceSettingsTab,
        focus_create_channel: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        let trimmed = space_id.trim().to_owned();
        if trimmed.is_empty() || trimmed == SYNTHETIC_DM_SPACE_ID {
            return;
        }
        let Some(space) = self
            .state
            .spaces
            .iter()
            .find(|s| s.id == trimmed && !s.is_synthetic_dm_bucket)
            .cloned()
        else {
            return;
        };
        let space_topic = self.state.space_topic(&trimmed).unwrap_or("").to_owned();
        let snapshot = self.state.space_settings_for(&trimmed).cloned();

        self.space_header_actions_menu = None;
        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;

        self.space_settings_form.open_for_space(
            trimmed.clone(),
            initial_tab,
            Some(&space),
            &space_topic,
            snapshot.as_ref(),
            cx,
        );
        self.active_modal = Some(ActiveModal::SpaceSettings);
        if focus_create_channel || initial_tab == SpaceSettingsTab::Channels {
            self.space_settings_form.focus_create_channel(window, cx);
        } else {
            self.space_settings_form.focus_profile(window, cx);
        }
        self.dispatch(CoreCommand::FetchSpaceSettings { space_id: trimmed });
        cx.notify();
    }

    pub fn submit_space_settings_profile(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let can_edit = can_edit_space_profile(snapshot);
        let busy = is_space_settings_busy(snapshot);
        let name_raw = self
            .space_settings_form
            .name_input
            .read(cx)
            .text()
            .to_owned();
        let topic_raw = self
            .space_settings_form
            .topic_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .space_settings_form
            .logic
            .prepare_save_profile(&name_raw, &topic_raw, can_edit, busy)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn pick_space_settings_avatar(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        if !can_edit_space_profile(snapshot)
            || space_id.is_empty()
            || space_id == SYNTHETIC_DM_SPACE_ID
        {
            return;
        }
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select Space avatar image (PNG, JPEG, or WebP)".into()),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };

            let _ = this.update(cx, |shell, cx| {
                let space_still_exists = shell
                    .state
                    .spaces
                    .iter()
                    .any(|s| s.id == space_id && !s.is_synthetic_dm_bucket);
                if !space_still_exists {
                    return;
                }
                shell.dispatch_desktop(DesktopCommand::ReadSpaceAvatarFile {
                    space_id: space_id.clone(),
                    path,
                });
                if shell.space_settings_form.logic.space_id == space_id {
                    shell.space_settings_form.logic.profile_error = None;
                    shell.space_settings_form.logic.avatar_notice =
                        Some("Reading selected avatar image...".to_owned());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn confirm_leave_space_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let busy = is_space_settings_busy(self.state.space_settings_for(&space_id));
        match self.space_settings_form.logic.confirm_leave_command(busy) {
            Ok(cmd) => {
                self.dispatch(cmd);
                self.close_modal(window, cx);
            }
            Err(_) => {
                cx.notify();
            }
        }
    }

    pub fn submit_space_settings_create_channel(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let can_manage = can_manage_space_children(snapshot);
        let busy = is_space_settings_busy(snapshot);
        let name_raw = self
            .space_settings_form
            .new_channel_name_input
            .read(cx)
            .text()
            .to_owned();
        let topic_raw = self
            .space_settings_form
            .new_channel_topic_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .space_settings_form
            .logic
            .prepare_create_channel(&name_raw, &topic_raw, can_manage, busy)
        {
            self.space_settings_form
                .new_channel_name_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.space_settings_form
                .new_channel_topic_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn dispatch_space_add_existing_room(&mut self, room_id: String, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id).cloned();
        let can_manage = can_manage_space_children(snapshot.as_ref());
        let busy = is_space_settings_busy(snapshot.as_ref());
        let children = snapshot
            .as_ref()
            .map(|s| s.children.as_slice())
            .unwrap_or(&[]);
        if let Ok(cmd) = self.space_settings_form.logic.prepare_add_existing_room(
            &room_id,
            &self.state.spaces,
            children,
            can_manage,
            busy,
        ) {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_space_settings_add_raw_room(&mut self, cx: &mut Context<Self>) {
        let raw_id = self
            .space_settings_form
            .add_room_id_input
            .read(cx)
            .text()
            .to_owned();
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id).cloned();
        let can_manage = can_manage_space_children(snapshot.as_ref());
        let busy = is_space_settings_busy(snapshot.as_ref());
        let children = snapshot
            .as_ref()
            .map(|s| s.children.as_slice())
            .unwrap_or(&[]);
        if let Ok(cmd) = self.space_settings_form.logic.prepare_add_existing_room(
            &raw_id,
            &self.state.spaces,
            children,
            can_manage,
            busy,
        ) {
            self.space_settings_form
                .add_room_id_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn dispatch_space_reorder_child(&mut self, child_room_id: String, new_index: usize) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        if !can_manage_space_children(snapshot) {
            return;
        }
        self.dispatch(CoreCommand::ReorderSpaceChild {
            space_id,
            child_room_id,
            new_index,
        });
    }

    pub fn dispatch_space_toggle_child_suggested(
        &mut self,
        child_room_id: String,
        suggested: bool,
    ) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        if !can_manage_space_children(snapshot) {
            return;
        }
        self.dispatch(CoreCommand::SetSpaceChildSuggested {
            space_id,
            child_room_id,
            suggested,
        });
    }

    pub fn confirm_space_remove_child(&mut self, cx: &mut Context<Self>) {
        let space_id = self.space_settings_form.logic.space_id.clone();
        let snapshot = self.state.space_settings_for(&space_id);
        let can_manage = can_manage_space_children(snapshot);
        let busy = is_space_settings_busy(snapshot);
        if let Ok(cmd) = self
            .space_settings_form
            .logic
            .confirm_remove_child_command(can_manage, busy)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn open_room_settings_modal(
        &mut self,
        room_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        let trimmed = room_id.trim().to_owned();
        if trimmed.is_empty() {
            return;
        }
        let Some(room) = self
            .state
            .rooms
            .iter()
            .find(|r| r.id == trimmed && !r.is_invited)
            .cloned()
        else {
            return;
        };

        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.voice_details_popover = None;
        self.participant_mixer_popover = None;
        self.local_preview.close_context_menu();
        self.user_profile_target = None;
        self.emoji_picker.open_target = None;

        let snapshot = self.state.room_settings_for(&trimmed).cloned();
        self.room_settings_form.open_for_room(
            trimmed.clone(),
            Some(&room),
            snapshot.as_ref(),
            &self.state.spaces,
            cx,
        );
        self.active_modal = Some(ActiveModal::RoomSettings);
        self.room_settings_form.focus_initial(window, cx);
        self.dispatch(CoreCommand::FetchRoomSettings {
            room_id: trimmed.clone(),
        });
        self.dispatch(CoreCommand::FetchRoomNotificationMode { room_id: trimmed });
        cx.notify();
    }

    pub fn submit_room_settings_profile(&mut self, cx: &mut Context<Self>) {
        let name_raw = self
            .room_settings_form
            .name_input
            .read(cx)
            .text()
            .to_owned();
        let topic_raw = self
            .room_settings_form
            .topic_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .room_settings_form
            .logic
            .prepare_save_profile(&name_raw, &topic_raw)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn pick_room_avatar(&mut self, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select Room avatar image (PNG, JPEG, or WebP)".into()),
        });

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let file_path = path.to_string_lossy().into_owned();

            let _ = this.update(cx, |shell, cx| {
                let room_still_exists = shell
                    .state
                    .rooms
                    .iter()
                    .any(|r| r.id == room_id && !r.is_invited);
                if !room_still_exists {
                    return;
                }
                shell.dispatch(CoreCommand::SetRoomAvatar {
                    room_id: room_id.clone(),
                    file_path,
                });
                if shell.room_settings_form.logic.room_id == room_id {
                    shell.room_settings_form.logic.avatar_notice =
                        Some("Room avatar update sent.".to_owned());
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn submit_room_settings_join_rule(&mut self, cx: &mut Context<Self>) {
        let fallback_raw = self
            .room_settings_form
            .restricted_space_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self
            .room_settings_form
            .logic
            .prepare_apply_join_rule(&fallback_raw)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn submit_room_settings_add_alias(&mut self, cx: &mut Context<Self>) {
        let alias_raw = self
            .room_settings_form
            .alias_input
            .read(cx)
            .text()
            .to_owned();
        if let Ok(cmd) = self.room_settings_form.logic.prepare_add_alias(&alias_raw) {
            self.room_settings_form
                .alias_input
                .update(cx, |inp, cx| inp.clear(cx));
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn dispatch_room_alias_action(&mut self, action: RoomAliasAction, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        if room_id.trim().is_empty() {
            return;
        }
        self.room_settings_form.logic.alias_error = None;
        self.room_settings_form.logic.alias_notice = Some("Room alias update sent.".to_owned());
        self.dispatch(CoreCommand::ManageRoomAlias { room_id, action });
        cx.notify();
    }

    pub fn request_room_settings_enable_e2ee(&mut self, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        let snapshot = self.state.room_settings_for(&room_id);
        let is_encrypted = snapshot.is_some_and(|s| s.is_encrypted);
        let can_enable = snapshot.is_some_and(|s| s.permissions.can_enable_encryption);
        let _ = self
            .room_settings_form
            .logic
            .request_enable_e2ee_confirmation(is_encrypted, can_enable);
        cx.notify();
    }

    pub fn confirm_room_settings_enable_e2ee(&mut self, cx: &mut Context<Self>) {
        let room_id = self.room_settings_form.logic.room_id.clone();
        let snapshot = self.state.room_settings_for(&room_id);
        let is_encrypted = snapshot.is_some_and(|s| s.is_encrypted);
        let can_enable = snapshot.is_some_and(|s| s.permissions.can_enable_encryption);
        if let Ok(cmd) = self
            .room_settings_form
            .logic
            .confirm_enable_e2ee_command(is_encrypted, can_enable)
        {
            self.dispatch(cmd);
        }
        cx.notify();
    }

    pub fn confirm_leave_room_from_settings(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(cmd) = self.room_settings_form.logic.confirm_leave_command() {
            self.dispatch(cmd);
            self.close_modal(window, cx);
        } else {
            cx.notify();
        }
    }

    pub fn toggle_emoji_picker(
        &mut self,
        target: PickerTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.state.auth, AuthState::LoggedIn(_)) {
            return;
        }
        if self.emoji_picker.open_target == Some(target) {
            self.close_emoji_picker(window, cx);
        } else {
            self.emoji_picker.open_target = Some(target);
            self.emoji_picker.filter_input.update(cx, |input, cx| {
                input.clear(cx);
                input.focus(window, cx);
            });
            cx.notify();
        }
    }

    pub fn close_emoji_picker(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(target) = self.emoji_picker.open_target.take() {
            match target {
                PickerTarget::Main => self
                    .composer_input
                    .update(cx, |input, cx| input.focus(window, cx)),
                PickerTarget::Thread => self
                    .thread_composer_input
                    .update(cx, |input, cx| input.focus(window, cx)),
            }
            cx.notify();
        }
    }

    fn cleanup_modal_on_close(&mut self, cx: &mut Context<Self>) {
        match self.active_modal {
            Some(ActiveModal::Settings) => {
                if self.mic_meter.testing_idle_mic || self.rtc_state.local_testing_mic {
                    self.dispatch_rtc(RtcViewCommand::SetIdleMicTest(false));
                }
                self.clear_sensitive_recovery_inputs(cx);
                self.account_settings_form.reset(cx);
            }
            Some(ActiveModal::CreateSpace) => {
                self.create_space_form.reset(cx);
            }
            Some(ActiveModal::SpaceInvite) => {
                self.space_invite_form.reset(cx);
            }
            Some(ActiveModal::SpaceSettings) => {
                self.space_settings_form.reset(cx);
            }
            Some(ActiveModal::RoomSettings) => {
                self.room_settings_form.reset(cx);
            }
            Some(ActiveModal::Verification)
                if self.state.active_verification.as_ref().is_some_and(|v| {
                    matches!(
                        v.phase,
                        VerificationPhase::Done | VerificationPhase::Cancelled { .. }
                    )
                }) =>
            {
                self.dispatch(CoreCommand::ClearActiveVerification);
            }
            _ => {}
        }
    }

    pub fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.cleanup_modal_on_close(cx);
        let had_modal = self.active_modal.take().is_some();
        self.sync_mic_meter_streaming();
        if had_modal {
            self.sync_fullscreen_chrome_timer(cx);
            self.restore_workspace_focus(window, cx);
            cx.notify();
        }
    }

    pub fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.rtc_state.pending_takeover_prompt.is_some() {
            self.cancel_takeover_call(cx);
            self.restore_workspace_focus(window, cx);
            return;
        }
        let autocomplete_open = self
            .active_autocomplete_candidates(PickerTarget::Main, cx)
            .is_some_and(|(_, c)| !c.is_empty())
            || self
                .active_autocomplete_candidates(PickerTarget::Thread, cx)
                .is_some_and(|(_, c)| !c.is_empty())
            || self
                .active_mention_autocomplete_candidates(PickerTarget::Main, cx)
                .is_some_and(|(_, c)| !c.is_empty());

        let ctx = EscapeContext {
            lightbox_open: self.lightbox.is_some(),
            voice_note_recording_active: self.voice_note_recorder.is_recording(),
            sidebar_room_context_menu_open: self.sidebar_room_context_menu.is_some(),
            room_header_actions_menu_open: self.room_header_actions_menu.is_some(),
            space_header_actions_menu_open: self.space_header_actions_menu.is_some(),
            voice_details_popover_open: self.voice_details_popover.is_some(),
            participant_mixer_popover_open: self.participant_mixer_popover.is_some(),
            preview_context_menu_open: self.local_preview.context_menu_pos.is_some(),
            remote_stream_context_menu_open: self.remote_stream_context_menu.is_some(),
            member_moderation_confirm_open: self
                .member_action_popover
                .as_ref()
                .is_some_and(|p| p.pending_moderation.is_some()),
            member_action_popover_open: self.member_action_popover.is_some(),
            pinned_popover_open: self.pinned_popover.is_some(),
            user_profile_open: self.user_profile_target.is_some(),
            account_device_revoke_confirm_open: self.active_modal == Some(ActiveModal::Settings)
                && self.settings_tab == SettingsTab::Account
                && self.account_settings_form.device_revoke.is_armed(),
            has_modal: self.active_modal.is_some(),
            encoder_rack_open: self.encoder_rack_open,
            stage_fullscreen: self.stage_fullscreen,
            emoji_picker_open: self.emoji_picker.open_target.is_some(),
            reaction_picker_open: self.reaction_picker_target.is_some(),
            autocomplete_open,
            inline_edit_open: self.inline_edit_target.is_some(),
            pending_redact_open: self.pending_redact_target.is_some(),
            reply_target_open: self.state.active_reply_to_id.is_some(),
            members_invite_bar_open: self.members_invite_open,
            thread_drawer_open: self.state.active_thread_root_id.is_some(),
            members_panel_open: self.members_panel_open,
            search_panel_open: self.search_panel_open,
        };

        let Some(action) = resolve_escape_action(&ctx) else {
            return;
        };

        match action {
            EscapeAction::CloseLightbox => {
                self.close_lightbox(Some(window), cx);
            }
            EscapeAction::CancelVoiceNoteRecording => {
                self.cancel_voice_note_recording(cx);
                self.restore_workspace_focus(window, cx);
            }
            EscapeAction::CloseSidebarRoomContextMenu => self.close_sidebar_room_context_menu(cx),
            EscapeAction::CloseRoomHeaderActionsMenu => self.close_room_header_actions_menu(cx),
            EscapeAction::CloseSpaceHeaderActionsMenu => self.close_space_header_actions_menu(cx),
            EscapeAction::CloseVoiceDetailsPopover => self.close_voice_details_popover(cx),
            EscapeAction::CloseParticipantMixerPopover => self.close_participant_volume_mixer(cx),
            EscapeAction::ClosePreviewContextMenu => self.close_local_preview_context_menu(cx),
            EscapeAction::CloseRemoteStreamContextMenu => {
                self.close_remote_stream_context_menu(cx);
            }
            EscapeAction::CancelMemberModeration => self.cancel_member_moderation(cx),
            EscapeAction::CloseMemberActionPopover => self.close_member_action_popover(cx),
            EscapeAction::ClosePinnedPopover => self.close_pinned_popover(cx),
            EscapeAction::CloseUserProfile => self.close_user_profile(window, cx),
            EscapeAction::CancelAccountDeviceRevoke => self.cancel_device_revoke(cx),
            EscapeAction::CloseModal => self.close_modal(window, cx),
            EscapeAction::CollapseCallRack => {
                self.close_encoder_rack(cx);
            }
            EscapeAction::ExitStageFullscreen => {
                self.set_stage_fullscreen(false, window, cx);
            }
            EscapeAction::CloseEmojiPicker => self.close_emoji_picker(window, cx),
            EscapeAction::CloseReactionPicker => {
                self.reaction_picker_target = None;
                self.reaction_picker_filter
                    .update(cx, |inp, cx| inp.clear(cx));
                self.sync_timeline_lists();
                self.restore_workspace_focus(window, cx);
                cx.notify();
            }
            EscapeAction::DismissAutocomplete => {
                let _ = self.dismiss_active_autocomplete(PickerTarget::Main, cx)
                    || self.dismiss_active_autocomplete(PickerTarget::Thread, cx)
                    || self.dismiss_active_mention_autocomplete(cx);
            }
            EscapeAction::CancelInlineEdit => {
                self.inline_edit_target = None;
                self.inline_edit_input.update(cx, |inp, cx| inp.clear(cx));
                self.sync_timeline_lists();
                self.restore_workspace_focus(window, cx);
                cx.notify();
            }
            EscapeAction::CancelPendingRedact => {
                self.pending_redact_target = None;
                self.sync_timeline_lists();
                cx.notify();
            }
            EscapeAction::ClearReplyTarget => {
                self.set_main_reply_target(None, cx);
                self.restore_workspace_focus(window, cx);
            }
            EscapeAction::CloseMembersInviteBar => {
                self.close_members_invite_bar(cx);
                self.restore_workspace_focus(window, cx);
            }
            EscapeAction::CloseThreadDrawer => {
                self.dispatch(CoreCommand::SelectThread(None));
                self.composer_input
                    .update(cx, |input, cx| input.focus(window, cx));
            }
            EscapeAction::CloseMembersPanel => {
                self.close_members_panel(cx);
                self.restore_workspace_focus(window, cx);
            }
            EscapeAction::CloseSearchPanel => {
                self.close_search_panel(cx);
                self.restore_workspace_focus(window, cx);
            }
        }
    }

    pub fn quit_application(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.flush_main_room_draft();
        self.cancel_main_room_draft();
        self.clear_gpu_resources(Some(window), cx);
        let _ = close_popout_window_internally(cx);
        self.popped_out_stream_key = None;
        if self.active_ringtone.take().is_some() {
            self.dispatch_desktop(DesktopCommand::StopRingtone);
        }
        if cx.has_global::<ForegroundCoordinator>() {
            dispatch_app_quit_shutdown(cx);
        } else {
            self.dispatch_rtc(RtcViewCommand::Shutdown);
            cx.quit();
        }
    }

    fn dismiss_active_autocomplete(
        &mut self,
        target: PickerTarget,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some((trigger, candidates)) = self.active_autocomplete_candidates(target, cx) else {
            return false;
        };
        if candidates.is_empty() {
            return false;
        }
        let ac = match target {
            PickerTarget::Main => &mut self.main_autocomplete,
            PickerTarget::Thread => &mut self.thread_autocomplete,
        };
        ac.dismissed_trigger = Some((trigger.replace_range.start, trigger.query));
        cx.notify();
        true
    }

    pub fn active_autocomplete_candidates(
        &self,
        target: PickerTarget,
        cx: &App,
    ) -> Option<(ShortcodeTrigger, Vec<ShortcodeCandidate>)> {
        let (input_ent, ac) = match target {
            PickerTarget::Main => (&self.composer_input, &self.main_autocomplete),
            PickerTarget::Thread => (&self.thread_composer_input, &self.thread_autocomplete),
        };
        let input = input_ent.read(cx);
        let trigger =
            extract_shortcode_trigger(input.text(), input.cursor_offset(), input.has_selection())?;
        if let Some((ref start, ref q)) = ac.dismissed_trigger {
            if *start == trigger.replace_range.start && *q == trigger.query {
                return None;
            }
        }
        let resolved = self.state.resolved_packs_for_active_room();
        let candidates = rank_shortcode_candidates(
            &resolved.emoticons,
            &trigger.query,
            MAX_AUTOCOMPLETE_CANDIDATES,
        );
        if candidates.is_empty() {
            None
        } else {
            Some((trigger, candidates))
        }
    }

    pub fn accept_autocomplete_candidate(
        &mut self,
        target: PickerTarget,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((trigger, candidates)) = self.active_autocomplete_candidates(target, cx) else {
            return;
        };
        let Some(chosen) = candidates.get(idx).or_else(|| candidates.first()) else {
            return;
        };
        let replacement = build_completion_replacement(&chosen.shortcode);
        let input_ent = match target {
            PickerTarget::Main => self.composer_input.clone(),
            PickerTarget::Thread => self.thread_composer_input.clone(),
        };
        input_ent.update(cx, |input, cx| {
            input.replace_byte_range(trigger.replace_range, &replacement, cx);
            input.focus(window, cx);
        });
        let ac = match target {
            PickerTarget::Main => &mut self.main_autocomplete,
            PickerTarget::Thread => &mut self.thread_autocomplete,
        };
        ac.selected_idx = 0;
        ac.dismissed_trigger = None;
        cx.notify();
    }

    fn dismiss_active_mention_autocomplete(&mut self, cx: &mut Context<Self>) -> bool {
        let Some((trigger, candidates)) =
            self.active_mention_autocomplete_candidates(PickerTarget::Main, cx)
        else {
            return false;
        };
        if candidates.is_empty() {
            return false;
        }
        self.main_mention_autocomplete.dismissed_trigger =
            Some((trigger.replace_range.start, trigger.query));
        cx.notify();
        true
    }

    pub fn active_mention_autocomplete_candidates(
        &self,
        target: PickerTarget,
        cx: &App,
    ) -> Option<(MentionTrigger, Vec<MentionCandidate>)> {
        if target != PickerTarget::Main {
            return None;
        }
        if self.active_autocomplete_candidates(target, cx).is_some() {
            return None;
        }
        let room_id = self.state.active_room_id.as_str();
        if room_id.trim().is_empty() {
            return None;
        }
        let input = self.composer_input.read(cx);
        let trigger =
            extract_mention_trigger(input.text(), input.cursor_offset(), input.has_selection())?;
        if let Some((ref start, ref q)) = self.main_mention_autocomplete.dismissed_trigger {
            if *start == trigger.replace_range.start && *q == trigger.query {
                return None;
            }
        }
        let timeline = self.state.main_timeline_for_active_room();
        let collected = collect_mention_candidates(
            self.state.room_members_for(room_id),
            &timeline,
            self.state.auth.user_id(),
        );
        let candidates =
            rank_mention_candidates(&collected, &trigger.query, MAX_MENTION_CANDIDATES);
        if candidates.is_empty() {
            None
        } else {
            Some((trigger, candidates))
        }
    }

    pub fn accept_mention_autocomplete_candidate(
        &mut self,
        idx: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((trigger, candidates)) =
            self.active_mention_autocomplete_candidates(PickerTarget::Main, cx)
        else {
            return;
        };
        let Some(chosen) = candidates.get(idx).or_else(|| candidates.first()) else {
            return;
        };
        let replacement = build_mention_replacement(&chosen.user_id);
        self.composer_input.update(cx, |input, cx| {
            input.replace_byte_range(trigger.replace_range, &replacement, cx);
            input.focus(window, cx);
        });
        self.main_mention_autocomplete.selected_idx = 0;
        self.main_mention_autocomplete.dismissed_trigger = None;
        cx.notify();
    }

    fn stop_local_typing(&mut self, _cx: &mut Context<Self>) {
        self.typing_idle.cancel();
        self.last_typing_sent_at = None;
        if let Some(room_id) = self.local_typing_room_id.take() {
            self.dispatch(CoreCommand::SetTyping {
                room_id,
                typing: false,
            });
        }
    }

    fn emit_typing_for_composer_text(&mut self, trimmed_text: &str, cx: &mut Context<Self>) {
        if self.state.auth.user_id().is_none() {
            return;
        }
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        if trimmed_text.is_empty() {
            self.stop_local_typing(cx);
            return;
        }

        let elapsed = self.last_typing_sent_at.map(|t| t.elapsed());
        if should_send_typing_heartbeat(
            self.local_typing_room_id.as_deref(),
            &room_id,
            elapsed,
            TYPING_HEARTBEAT_INTERVAL,
        ) {
            self.local_typing_room_id = Some(room_id.clone());
            self.last_typing_sent_at = Some(Instant::now());
            self.dispatch(CoreCommand::SetTyping {
                room_id: room_id.clone(),
                typing: true,
            });
        }

        if !self.typing_idle.keystroke(Instant::now()) {
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let step = this.update(cx, |shell, cx| {
                let step = shell.typing_idle.poll(Instant::now());
                if step == TypingIdleStep::Expired {
                    shell.stop_local_typing(cx);
                }
                step
            });
            match step {
                Ok(TypingIdleStep::Sleep(remaining)) => bg.timer(remaining).await,
                Ok(TypingIdleStep::Expired | TypingIdleStep::Idle) | Err(_) => break,
            }
        })
        .detach();
    }

    fn on_main_composer_text_changed(&mut self, cx: &mut Context<Self>) {
        self.sync_main_room_draft(None, cx);
        let text = self.composer_input.read(cx).text().trim().to_owned();
        self.emit_typing_for_composer_text(&text, cx);
    }

    fn on_thread_composer_text_changed(&mut self, cx: &mut Context<Self>) {
        let text = self.thread_composer_input.read(cx).text().trim().to_owned();
        self.emit_typing_for_composer_text(&text, cx);
    }

    pub fn mark_room_as_read(
        &mut self,
        room_id: String,
        event_id: Option<String>,
        _cx: &mut Context<Self>,
    ) {
        if room_id.trim().is_empty() {
            return;
        }
        self.dispatch(CoreCommand::MarkRoomAsRead { room_id, event_id });
    }

    pub fn schedule_auto_mark_room_read(&mut self, cx: &mut Context<Self>) {
        if !self.can_auto_mark_active_room_read() {
            return;
        }
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        let latest_eid = self
            .state
            .main_timeline_for_active_room()
            .into_iter()
            .rev()
            .find(|i| {
                !matches!(i.delivery, ratrix_core::DeliveryState::Sending { .. })
                    && i.event_id.starts_with('$')
            })
            .map(|i| i.event_id.clone());
        let Some(latest_eid) = latest_eid else {
            return;
        };
        let last_read = self
            .state
            .room_read_state_for(&room_id)
            .and_then(|rs| rs.last_read_event_id.as_deref());
        let has_unread = self.state.active_room().is_some_and(|r| r.unread_count > 0)
            || self
                .state
                .room_read_state_for(&room_id)
                .is_some_and(|rs| rs.unread_divider_after_event_id.is_some());
        if last_read == Some(latest_eid.as_str()) && !has_unread {
            return;
        }
        if self.auto_read_last_dispatched.as_ref() == Some(&(room_id.clone(), latest_eid.clone())) {
            return;
        }

        self.auto_read_generation = self.auto_read_generation.wrapping_add(1);
        let generation = self.auto_read_generation;
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(Duration::from_millis(600)).await;
            let _ = this.update(cx, |shell, _cx| {
                if shell.auto_read_generation != generation
                    || !shell.can_auto_mark_active_room_read()
                    || shell.state.active_room_id != room_id
                    || shell.state.active_room().is_some_and(|r| r.is_invited)
                {
                    return;
                }
                shell.auto_read_last_dispatched = Some((room_id.clone(), latest_eid.clone()));
                shell.dispatch(CoreCommand::MarkRoomAsRead {
                    room_id,
                    event_id: Some(latest_eid),
                });
            });
        })
        .detach();
    }

    fn handle_composer_input_event(
        &mut self,
        target: PickerTarget,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            InputEvent::Changed | InputEvent::CursorMoved => {
                if matches!(event, InputEvent::Changed) {
                    match target {
                        PickerTarget::Main => self.on_main_composer_text_changed(cx),
                        PickerTarget::Thread => self.on_thread_composer_text_changed(cx),
                    }
                }
                let (input_ent, ac) = match target {
                    PickerTarget::Main => (&self.composer_input, &mut self.main_autocomplete),
                    PickerTarget::Thread => {
                        (&self.thread_composer_input, &mut self.thread_autocomplete)
                    }
                };
                let (current_trig, current_mention_trig) = {
                    let input = input_ent.read(cx);
                    let sc_trig = extract_shortcode_trigger(
                        input.text(),
                        input.cursor_offset(),
                        input.has_selection(),
                    )
                    .map(|t| (t.replace_range.start, t.query));
                    let m_trig = if target == PickerTarget::Main {
                        extract_mention_trigger(
                            input.text(),
                            input.cursor_offset(),
                            input.has_selection(),
                        )
                        .map(|t| (t.replace_range.start, t.query))
                    } else {
                        None
                    };
                    (sc_trig, m_trig)
                };
                if ac.dismissed_trigger != current_trig {
                    ac.dismissed_trigger = None;
                }
                ac.selected_idx = 0;

                if target == PickerTarget::Main {
                    if self.main_mention_autocomplete.dismissed_trigger != current_mention_trig {
                        self.main_mention_autocomplete.dismissed_trigger = None;
                    }
                    self.main_mention_autocomplete.selected_idx = 0;
                    if current_mention_trig.is_some()
                        && !self.state.active_room_id.trim().is_empty()
                        && self
                            .state
                            .room_members_for(&self.state.active_room_id)
                            .is_none()
                        && self
                            .mention_members_fetched_rooms
                            .insert(self.state.active_room_id.clone())
                    {
                        self.dispatch(CoreCommand::FetchRoomMembers {
                            room_id: self.state.active_room_id.clone(),
                        });
                    }
                }
                cx.notify();
            }
            InputEvent::MoveUp => {
                if self.active_autocomplete_candidates(target, cx).is_some() {
                    let ac = match target {
                        PickerTarget::Main => &mut self.main_autocomplete,
                        PickerTarget::Thread => &mut self.thread_autocomplete,
                    };
                    ac.selected_idx = ac.selected_idx.saturating_sub(1);
                    cx.notify();
                } else if self
                    .active_mention_autocomplete_candidates(target, cx)
                    .is_some()
                {
                    self.main_mention_autocomplete.selected_idx = self
                        .main_mention_autocomplete
                        .selected_idx
                        .saturating_sub(1);
                    cx.notify();
                } else {
                    let input_ent = match target {
                        PickerTarget::Main => self.composer_input.clone(),
                        PickerTarget::Thread => self.thread_composer_input.clone(),
                    };
                    input_ent.update(cx, |input, cx| {
                        input.move_line_up(cx);
                    });
                }
            }
            InputEvent::MoveDown => {
                if let Some((_, candidates)) = self.active_autocomplete_candidates(target, cx) {
                    let count = candidates.len();
                    let ac = match target {
                        PickerTarget::Main => &mut self.main_autocomplete,
                        PickerTarget::Thread => &mut self.thread_autocomplete,
                    };
                    if count > 0 {
                        ac.selected_idx = (ac.selected_idx + 1).min(count - 1);
                    }
                    cx.notify();
                } else if let Some((_, candidates)) =
                    self.active_mention_autocomplete_candidates(target, cx)
                {
                    let count = candidates.len();
                    if count > 0 {
                        self.main_mention_autocomplete.selected_idx =
                            (self.main_mention_autocomplete.selected_idx + 1).min(count - 1);
                    }
                    cx.notify();
                } else {
                    let input_ent = match target {
                        PickerTarget::Main => self.composer_input.clone(),
                        PickerTarget::Thread => self.thread_composer_input.clone(),
                    };
                    input_ent.update(cx, |input, cx| {
                        input.move_line_down(cx);
                    });
                }
            }
            InputEvent::TabNext => {
                if self.active_autocomplete_candidates(target, cx).is_some() {
                    let idx = match target {
                        PickerTarget::Main => self.main_autocomplete.selected_idx,
                        PickerTarget::Thread => self.thread_autocomplete.selected_idx,
                    };
                    self.accept_autocomplete_candidate(target, idx, window, cx);
                } else if self
                    .active_mention_autocomplete_candidates(target, cx)
                    .is_some()
                {
                    let idx = self.main_mention_autocomplete.selected_idx;
                    self.accept_mention_autocomplete_candidate(idx, window, cx);
                }
            }
            InputEvent::Submit => {
                if self.active_autocomplete_candidates(target, cx).is_some() {
                    let idx = match target {
                        PickerTarget::Main => self.main_autocomplete.selected_idx,
                        PickerTarget::Thread => self.thread_autocomplete.selected_idx,
                    };
                    self.accept_autocomplete_candidate(target, idx, window, cx);
                    return;
                }
                if self
                    .active_mention_autocomplete_candidates(target, cx)
                    .is_some()
                {
                    let idx = self.main_mention_autocomplete.selected_idx;
                    self.accept_mention_autocomplete_candidate(idx, window, cx);
                    return;
                }
                match target {
                    PickerTarget::Main => self.send_main_message(cx),
                    PickerTarget::Thread => {
                        if let Some(root_id) = self.state.active_thread_root_id.clone() {
                            self.send_thread_message(root_id, cx);
                        }
                    }
                }
            }
            InputEvent::ShiftSubmit | InputEvent::TabPrev => {}
            InputEvent::PasteImage { bytes, format_hint } => {
                if target == PickerTarget::Main {
                    self.stage_clipboard_image(bytes.clone(), format_hint.clone(), cx);
                }
            }
            InputEvent::PasteFiles(paths) => {
                if target == PickerTarget::Main {
                    let room_id = self.state.active_room_id.clone();
                    self.stage_dropped_paths(room_id, paths.clone(), cx);
                }
            }
        }
    }

    pub fn set_main_reply_target(
        &mut self,
        reply_to_event_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.dispatch(CoreCommand::SetReplyTarget(reply_to_event_id.clone()));
        self.sync_main_room_draft(Some(reply_to_event_id), cx);
    }

    fn dispatch_pending_draft(&mut self, pending: PendingRoomDraft) {
        if let Some(cmd) = self.draft_sync.next_command_if_changed(
            &pending.room_id,
            pending.body,
            pending.reply_to_event_id,
        ) {
            self.dispatch(cmd);
        }
    }

    /// Synchronously dispatches any trailing-debounced `SetRoomDraft` for its recorded room.
    fn flush_main_room_draft(&mut self) {
        if let Some(pending) = self.draft_debounce.take_pending() {
            self.dispatch_pending_draft(pending);
        }
    }

    /// Drops any pending debounced draft (programmatic clear/send).
    fn cancel_main_room_draft(&mut self) {
        let _ = self.draft_debounce.cancel();
    }

    fn poll_main_draft_debounce(&mut self) -> Option<Duration> {
        match self.draft_debounce.poll(Instant::now()) {
            DraftDebounceStep::Sleep(remaining) => Some(remaining),
            DraftDebounceStep::Flush(pending) => {
                self.dispatch_pending_draft(pending);
                None
            }
            DraftDebounceStep::Idle => None,
        }
    }

    fn sync_main_room_draft(
        &mut self,
        reply_override: Option<Option<String>>,
        cx: &mut Context<Self>,
    ) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        let body = self.composer_input.read(cx).text().to_owned();
        let reply_to = reply_override.unwrap_or_else(|| self.state.active_reply_to_id.clone());
        self.draft_sync.mark_room_hydrated(&room_id);
        if !self
            .draft_debounce
            .schedule(Instant::now(), &room_id, body, reply_to)
        {
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| loop {
            let next = this.update(cx, |shell, _cx| shell.poll_main_draft_debounce());
            match next {
                Ok(Some(remaining)) => bg.timer(remaining).await,
                Ok(None) | Err(_) => break,
            }
        })
        .detach();
    }

    pub fn stage_clipboard_image(
        &mut self,
        bytes: Vec<u8>,
        format_hint: Option<String>,
        cx: &mut Context<Self>,
    ) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        self.pending_stage_room_id = Some(room_id);
        self.composer_error_notice = None;
        self.dispatch_desktop(DesktopCommand::StageClipboardImage {
            bytes,
            suggested_filename: None,
            format_hint,
        });
        cx.notify();
    }

    pub fn stage_dropped_paths(
        &mut self,
        room_id: String,
        paths: Vec<PathBuf>,
        cx: &mut Context<Self>,
    ) {
        if room_id.trim().is_empty()
            || paths.is_empty()
            || self.state.active_room().is_some_and(|r| r.is_invited)
        {
            return;
        }
        self.pending_stage_room_id = Some(room_id);
        self.composer_error_notice = None;
        self.dispatch_desktop(DesktopCommand::StageDroppedPaths { paths });
        cx.notify();
    }

    pub fn remove_staged_attachment(
        &mut self,
        room_id: &str,
        attachment_id: &str,
        cx: &mut Context<Self>,
    ) {
        if self.staged_attachments.remove(room_id, attachment_id) {
            cx.notify();
        }
    }

    pub fn clear_staged_attachments(&mut self, room_id: &str, cx: &mut Context<Self>) {
        if self.staged_attachments.clear_room(room_id) {
            cx.notify();
        }
    }

    pub fn dismiss_composer_error(&mut self, cx: &mut Context<Self>) {
        self.composer_error_notice = None;
        self.voice_note_recorder.dismiss_error();
        cx.notify();
    }

    pub fn start_voice_note_recording(&mut self, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.trim().is_empty() || self.state.active_room().is_some_and(|r| r.is_invited) {
            return;
        }
        let reply_to = self.state.active_reply_to_id.clone();
        if self.voice_note_recorder.start(room_id, reply_to) {
            self.composer_error_notice = None;
            self.dispatch_desktop(DesktopCommand::StartVoiceNoteRecording);
            cx.notify();
        }
    }

    pub fn stop_and_send_voice_note(&mut self, cx: &mut Context<Self>) {
        if self.voice_note_recorder.mark_stopping() {
            self.dispatch_desktop(DesktopCommand::StopVoiceNoteRecording);
            cx.notify();
        }
    }

    pub fn cancel_voice_note_recording(&mut self, cx: &mut Context<Self>) {
        if self.voice_note_recorder.is_recording() {
            self.voice_note_recorder.finish_cancelled();
            self.dispatch_desktop(DesktopCommand::CancelVoiceNoteRecording);
            cx.notify();
        }
    }

    pub fn on_attachments_staged(
        &mut self,
        attachments: Vec<StagedAttachment>,
        cx: &mut Context<Self>,
    ) {
        let target_room = self
            .pending_stage_room_id
            .take()
            .unwrap_or_else(|| self.state.active_room_id.clone());
        if target_room.trim().is_empty() || attachments.is_empty() {
            return;
        }
        self.staged_attachments.add(&target_room, attachments);
        cx.notify();
    }

    pub fn on_attachment_stage_failed(&mut self, errors: Vec<String>, cx: &mut Context<Self>) {
        self.pending_stage_room_id = None;
        if !errors.is_empty() {
            self.composer_error_notice = Some(errors.join(" • "));
            cx.notify();
        }
    }

    pub fn on_voice_note_progress(
        &mut self,
        elapsed_ms: u64,
        peak_level: f32,
        preview_bars: Vec<f32>,
        cx: &mut Context<Self>,
    ) {
        if self
            .voice_note_recorder
            .update_progress(elapsed_ms, peak_level, preview_bars)
        {
            cx.notify();
        }
    }

    pub fn on_voice_note_recorded(
        &mut self,
        filename: String,
        mime_type: String,
        duration_ms: u64,
        waveform: Vec<u16>,
        data: Vec<u8>,
        cx: &mut Context<Self>,
    ) {
        if let Some(cmd) = self.voice_note_recorder.finish_recorded(
            filename,
            mime_type,
            duration_ms,
            waveform,
            data,
        ) {
            if let CoreCommand::SendVoiceNote { ref room_id, .. } = cmd {
                if room_id == &self.state.active_room_id {
                    self.cancel_main_room_draft();
                    self.composer_input
                        .update(cx, |inp, cx| inp.set_text_silent(String::new(), cx));
                    self.draft_sync.record_synced(room_id, String::new(), None);
                }
            }
            self.dispatch(cmd);
            cx.notify();
        }
    }

    pub fn on_voice_note_cancelled(&mut self, cx: &mut Context<Self>) {
        self.voice_note_recorder.finish_cancelled();
        cx.notify();
    }

    pub fn on_voice_note_failed(&mut self, message: String, cx: &mut Context<Self>) {
        self.voice_note_recorder.finish_failed(message);
        cx.notify();
    }

    pub fn insert_emoji_into_composer(
        &mut self,
        target: PickerTarget,
        shortcode: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let insertion = build_completion_replacement(shortcode);
        self.insert_text_into_composer(target, &insertion, window, cx);
    }

    pub fn insert_unicode_emoji_into_composer(
        &mut self,
        target: PickerTarget,
        emoji: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.insert_text_into_composer(target, emoji, window, cx);
    }

    fn insert_text_into_composer(
        &mut self,
        target: PickerTarget,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let input_ent = match target {
            PickerTarget::Main => self.composer_input.clone(),
            PickerTarget::Thread => self.thread_composer_input.clone(),
        };
        input_ent.update(cx, |input, cx| {
            let pos = input.cursor_offset();
            input.replace_byte_range(pos..pos, text, cx);
        });
        self.close_emoji_picker(window, cx);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_sticker_from_picker(
        &mut self,
        target: PickerTarget,
        shortcode: String,
        body: String,
        mxc_uri: String,
        mime_type: String,
        width: Option<u32>,
        height: Option<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let room_id = self.state.active_room_id.clone();
        if room_id.is_empty() {
            return;
        }
        let thread_root_event_id = match target {
            PickerTarget::Main => None,
            PickerTarget::Thread => self.state.active_thread_root_id.clone(),
        };
        self.next_txn_seq += 1;
        let client_txn_id = format!("ratrix-stk-{}", self.next_txn_seq);
        self.stop_local_typing(cx);
        self.dispatch(CoreCommand::SendSticker {
            room_id,
            client_txn_id,
            shortcode,
            body,
            mxc_uri,
            mime_type,
            width,
            height,
            thread_root_event_id,
        });
        self.close_emoji_picker(window, cx);
    }

    pub fn pick_pack_image_file(&mut self, cx: &mut Context<Self>) {
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select PNG, WebP, GIF, or JPEG for image pack".into()),
        });
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let res = bg
                .spawn(async move {
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    let (width, height, mime_type) = probe_image_dimensions(&bytes)?;
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("emote.png")
                        .to_owned();
                    let stem = path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("")
                        .chars()
                        .map(|c| {
                            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                                c
                            } else {
                                '_'
                            }
                        })
                        .collect::<String>();
                    Ok::<_, String>((
                        StagedPackImage {
                            filename,
                            mime_type,
                            bytes: Arc::from(bytes),
                            width,
                            height,
                        },
                        stem,
                    ))
                })
                .await;

            let _ = this.update(cx, |shell, cx| {
                match res {
                    Ok((staged, stem)) => {
                        shell.pack_manager_form.staged_file = Some(staged);
                        shell.pack_manager_form.validation_error = None;
                        if shell
                            .pack_manager_form
                            .upload_shortcode_input
                            .read(cx)
                            .text()
                            .trim()
                            .is_empty()
                            && !stem.is_empty()
                        {
                            shell
                                .pack_manager_form
                                .upload_shortcode_input
                                .update(cx, |i, cx| i.set_text(stem, cx));
                        }
                    }
                    Err(err) => {
                        shell.pack_manager_form.validation_error = Some(err);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn submit_pack_entry_upload(
        &mut self,
        target_id: String,
        state_key: String,
        cx: &mut Context<Self>,
    ) {
        let Some(staged) = self.pack_manager_form.staged_file.clone() else {
            self.pack_manager_form.validation_error =
                Some("Select an image file first.".to_owned());
            cx.notify();
            return;
        };
        let shortcode = self
            .pack_manager_form
            .upload_shortcode_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        if let Err(err) = ratrix_core::validate_shortcode(&shortcode) {
            self.pack_manager_form.validation_error = Some(err);
            cx.notify();
            return;
        }
        let usage = ratrix_core::ImagePackUsage {
            emoticon: self.pack_manager_form.upload_use_emoticon,
            sticker: self.pack_manager_form.upload_use_sticker,
        };
        if usage.is_empty() {
            self.pack_manager_form.validation_error =
                Some("Enable at least [EMOTE] or [STICKER] usage.".to_owned());
            cx.notify();
            return;
        }
        self.pack_manager_form.validation_error = None;
        self.pack_manager_form.staged_file = None;
        self.pack_manager_form
            .upload_shortcode_input
            .update(cx, |i, cx| i.clear(cx));
        self.dispatch(CoreCommand::UploadPackEntry {
            target_id,
            state_key,
            pack_display_name: None,
            shortcode,
            mime_type: staged.mime_type,
            bytes: staged.bytes,
            width: Some(staged.width),
            height: Some(staged.height),
            usage,
        });
        cx.notify();
    }

    pub fn activate_quick_jump_target(
        &mut self,
        item: QuickSwitcherItem,
        join_voice: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let call_active = self.rtc_state.connection.is_active();
        let plan = plan_quick_switcher_activation_with_call_state(&item, join_voice, call_active);
        self.recent_nav_history.record_key(plan.recent_key);
        for cmd in plan.core_commands {
            self.dispatch(cmd);
        }
        if let Some(rtc_cmd) = plan.rtc_command {
            match rtc_cmd {
                RtcViewCommand::JoinCall { room_id } => self.join_call_in_room(room_id),
                other => self.dispatch_rtc(other),
            }
        }
        self.active_modal = None;
        self.sync_mic_meter_streaming();
        self.quick_jump_selected_idx = 0;
        self.quick_jump_input
            .update(cx, |input, cx| input.clear(cx));
        if plan.focus_composer {
            self.composer_input
                .update(cx, |input, cx| input.focus(window, cx));
        } else {
            self.restore_workspace_focus(window, cx);
        }
        cx.notify();
    }

    pub fn submit_login_form(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        let hs = self.login_form.homeserver_input.read(cx).text().to_owned();
        let user = self.login_form.username_input.read(cx).text().to_owned();
        let pw = self.login_form.password_input.read(cx).text().to_owned();
        let passphrase_opt = if self.login_form.bootstrap.keyring_available {
            None
        } else {
            Some(
                self.login_form
                    .store_passphrase_input
                    .read(cx)
                    .text()
                    .to_owned(),
            )
        };

        let validated =
            match validate_login_form_detailed(&hs, &user, &pw, passphrase_opt.as_deref()) {
                Ok(v) => v,
                Err((field, err)) => {
                    self.login_form
                        .set_validation_error(Some(field), err, window, cx);
                    return;
                }
            };

        self.login_form.clear_validation_error(cx);
        let store_dir = self.login_form.bootstrap.store_dir.clone();

        if let Some(manual_passphrase) = validated.store_passphrase {
            self.dispatch(CoreCommand::Login {
                homeserver_url: validated.homeserver_url,
                username: validated.username,
                password: validated.password,
                store_dir,
                store_passphrase: manual_passphrase,
            });
            return;
        }

        let resolver = Arc::clone(&self.login_form.bootstrap.resolve_or_create_passphrase);
        let prior_clear = self.login_form.pending_keyring_clear.take();
        let window_handle = window.map(|w| w.window_handle());
        self.login_form.pending_keyring_lookup = true;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(rx) = prior_clear {
                let _ = rx.recv_async().await;
            }
            let res = bg.spawn(async move { resolver() }).await;
            let mut focus_passphrase_handle = None;
            let _ = this.update(cx, |shell, cx| {
                shell.login_form.pending_keyring_lookup = false;
                match res {
                    Ok(passphrase) => {
                        shell.dispatch(CoreCommand::Login {
                            homeserver_url: validated.homeserver_url,
                            username: validated.username,
                            password: validated.password,
                            store_dir,
                            store_passphrase: SecretString::new(passphrase),
                        });
                    }
                    Err(err) => {
                        // Flip keyring_available = false so the manual passphrase input
                        // immediately appears instead of stranding the user.
                        shell.login_form.bootstrap.apply_runtime_keyring_failure();
                        shell.login_form.set_validation_error(
                            Some(LoginField::StorePassphrase),
                            err,
                            None,
                            cx,
                        );
                        focus_passphrase_handle = Some(
                            shell
                                .login_form
                                .store_passphrase_input
                                .read(cx)
                                .focus_handle(cx),
                        );
                    }
                }
            });
            if let (Some(wh), Some(fh)) = (window_handle, focus_passphrase_handle) {
                let _ = wh.update(cx, |_, window, cx| {
                    window.focus(&fh, cx);
                });
            }
        })
        .detach();
    }

    pub fn submit_restore_with_passphrase(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let passphrase = self
            .login_form
            .store_passphrase_input
            .read(cx)
            .text()
            .to_owned();
        if passphrase.is_empty() {
            self.login_form.set_validation_error(
                Some(LoginField::StorePassphrase),
                "Enter your local store passphrase to unlock the saved session.".to_owned(),
                window,
                cx,
            );
            return;
        }
        self.login_form.clear_validation_error(cx);
        self.dispatch(CoreCommand::RestoreSession {
            store_dir: self.login_form.bootstrap.store_dir.clone(),
            store_passphrase: SecretString::new(passphrase),
        });
    }

    pub fn discover_homeserver_auth(
        &mut self,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let raw_hs = self.login_form.homeserver_input.read(cx).text().to_owned();
        let validated_hs = match validate_homeserver_input(&raw_hs) {
            Ok(v) => v,
            Err(err) => {
                self.login_form
                    .set_validation_error(Some(LoginField::Homeserver), err, window, cx);
                return;
            }
        };
        self.login_form.clear_validation_error(cx);
        self.dispatch(CoreCommand::DiscoverHomeserverAuth {
            homeserver_input: validated_hs,
        });
    }

    pub fn start_oauth_login(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        self.start_oauth_login_with_prompt(false, window, cx);
    }

    pub fn start_oauth_login_with_prompt(
        &mut self,
        prompt_create: bool,
        window: Option<&mut Window>,
        cx: &mut Context<Self>,
    ) {
        let raw_hs = self.login_form.homeserver_input.read(cx).text().to_owned();
        let validated_hs = match validate_homeserver_input(&raw_hs) {
            Ok(v) => v,
            Err(err) => {
                self.login_form
                    .set_validation_error(Some(LoginField::Homeserver), err, window, cx);
                return;
            }
        };

        let store_dir = self.login_form.bootstrap.store_dir.clone();
        if !self.login_form.bootstrap.keyring_available {
            let pass = self
                .login_form
                .store_passphrase_input
                .read(cx)
                .text()
                .to_owned();
            if pass.is_empty() {
                self.login_form.set_validation_error(
                    Some(LoginField::StorePassphrase),
                    "Local store passphrase is required when the OS keyring is unavailable."
                        .to_owned(),
                    window,
                    cx,
                );
                return;
            }
            self.login_form.clear_validation_error(cx);
            self.dispatch(CoreCommand::StartOAuthLogin {
                homeserver_input: validated_hs,
                store_dir,
                store_passphrase: SecretString::new(pass),
                prompt_create,
            });
            return;
        }

        self.login_form.clear_validation_error(cx);
        let resolver = Arc::clone(&self.login_form.bootstrap.resolve_or_create_passphrase);
        let prior_clear = self.login_form.pending_keyring_clear.take();
        let window_handle = window.map(|w| w.window_handle());
        self.login_form.pending_keyring_lookup = true;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            if let Some(rx) = prior_clear {
                let _ = rx.recv_async().await;
            }
            let res = bg.spawn(async move { resolver() }).await;
            let mut focus_passphrase_handle = None;
            let _ = this.update(cx, |shell, cx| {
                shell.login_form.pending_keyring_lookup = false;
                match res {
                    Ok(passphrase) => {
                        shell.dispatch(CoreCommand::StartOAuthLogin {
                            homeserver_input: validated_hs,
                            store_dir,
                            store_passphrase: SecretString::new(passphrase),
                            prompt_create,
                        });
                    }
                    Err(err) => {
                        shell.login_form.bootstrap.apply_runtime_keyring_failure();
                        shell.login_form.set_validation_error(
                            Some(LoginField::StorePassphrase),
                            err,
                            None,
                            cx,
                        );
                        focus_passphrase_handle = Some(
                            shell
                                .login_form
                                .store_passphrase_input
                                .read(cx)
                                .focus_handle(cx),
                        );
                    }
                }
            });
            if let (Some(wh), Some(fh)) = (window_handle, focus_passphrase_handle) {
                let _ = wh.update(cx, |_, window, cx| {
                    window.focus(&fh, cx);
                });
            }
        })
        .detach();
    }

    pub fn trigger_create_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let current_hs = self
            .login_form
            .homeserver_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let matching_disc = self
            .state
            .auth_discovery
            .as_ref()
            .filter(|d| d.input == current_hs)
            .cloned();
        match resolve_create_account_action(&current_hs, matching_disc.as_ref()) {
            CreateAccountAction::StartOAuthCreate => {
                self.start_oauth_login_with_prompt(true, Some(window), cx);
            }
            CreateAccountAction::OpenUrl(url) => {
                if is_allowed_browser_url(&url) {
                    cx.open_url(&url);
                }
            }
        }
    }

    pub fn reset_local_store_for_fresh_login(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.login_form.bootstrap.mark_session_cleared();
        self.login_form.confirm_reset_store = false;
        self.login_form.clear_sensitive(cx);
        self.dispatch(CoreCommand::DismissError);

        let prior_clear = self.login_form.pending_keyring_clear.take();
        let reset_fn = Arc::clone(&self.login_form.bootstrap.clear_local_session_store);
        let (done_tx, done_rx) = flume::bounded::<()>(1);
        self.login_form.pending_keyring_clear = Some(done_rx);
        cx.background_executor()
            .spawn(async move {
                if let Some(rx) = prior_clear {
                    let _ = rx.recv_async().await;
                }
                reset_fn();
                let _ = done_tx.send(());
            })
            .detach();

        self.login_form.focus_initial(window, cx);
        cx.notify();
    }

    pub fn mark_oauth_url_copied(&mut self, cx: &mut Context<Self>) {
        self.login_form.oauth_url_copied = true;
        self.login_form.oauth_url_copied_gen = self.login_form.oauth_url_copied_gen.wrapping_add(1);
        let expected_gen = self.login_form.oauth_url_copied_gen;
        cx.notify();

        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            bg.timer(std::time::Duration::from_secs(2)).await;
            let _ = this.update(cx, |shell, cx| {
                if shell.login_form.oauth_url_copied_gen == expected_gen
                    && shell.login_form.oauth_url_copied
                {
                    shell.login_form.oauth_url_copied = false;
                    cx.notify();
                }
            });
        })
        .detach();
    }

    pub fn logout_account(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.outgoing_ringing_room_id = None;
        if self.active_ringtone.take().is_some() {
            self.dispatch_desktop(DesktopCommand::StopRingtone);
        }
        if self.stage_fullscreen {
            self.set_stage_fullscreen(false, window, cx);
        }
        self.remote_stream_context_menu = None;
        if self.popped_out_stream_key.take().is_some() {
            let _ = close_popout_window_internally(cx);
        }
        self.call_stage_override = CallStageOverride::Auto;
        self.dispatch_rtc(RtcViewCommand::SetIdleMicTest(false));
        self.dispatch_rtc(RtcViewCommand::LeaveCall);
        self.clear_gpu_resources(Some(window), cx);
        self.room_header_actions_menu = None;
        self.sidebar_room_context_menu = None;
        self.room_modal_form.reset(cx);
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.attached_video_streams.clear();
            coord.outgoing_ringing_room_id = None;
            coord.active_ringtone = None;
        }
        // Keep `has_saved_session` synchronized immediately on Logout.
        self.login_form.bootstrap.mark_session_cleared();
        self.login_form.confirm_reset_store = false;
        self.login_form.oauth_url_copied = false;

        // Serialize `clear_saved_passphrase` via completion channel so an immediate re-login
        // cannot race with the background keyring deletion.
        let prior_clear = self.login_form.pending_keyring_clear.take();
        let clear_fn = Arc::clone(&self.login_form.bootstrap.clear_saved_passphrase);
        let (done_tx, done_rx) = flume::bounded::<()>(1);
        self.login_form.pending_keyring_clear = Some(done_rx);
        cx.background_executor()
            .spawn(async move {
                if let Some(rx) = prior_clear {
                    let _ = rx.recv_async().await;
                }
                clear_fn();
                let _ = done_tx.send(());
            })
            .detach();
        self.stop_local_typing(cx);
        self.flush_main_room_draft();
        self.cancel_main_room_draft();
        self.dispatch(CoreCommand::Logout);
        self.close_modal(window, cx);
    }

    pub fn send_main_message(&mut self, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.is_empty() {
            return;
        }
        let body = self.composer_input.read(cx).text().to_owned();
        let staged = self.staged_attachments.take_room(&room_id);
        let has_text = !body.trim().is_empty();
        if !has_text && staged.is_empty() {
            return;
        }

        let reply_to_event_id = self.state.active_reply_to_id.clone();
        self.flush_main_room_draft();
        self.cancel_main_room_draft();
        self.stop_local_typing(cx);
        self.composer_input
            .update(cx, |input, cx| input.set_text_silent(String::new(), cx));
        self.draft_sync.record_synced(&room_id, String::new(), None);
        self.scroll_main_timeline_to_bottom(cx);

        for item in staged {
            self.dispatch(item.into_send_command(room_id.clone(), None));
        }

        if has_text {
            self.next_txn_seq += 1;
            let client_txn_id = format!("ratrix-txn-{}", self.next_txn_seq);
            self.dispatch(CoreCommand::SendMessage {
                room_id,
                client_txn_id,
                body,
                reply_to_event_id,
                thread_root_event_id: None,
            });
        } else {
            if reply_to_event_id.is_some() {
                self.dispatch(CoreCommand::SetReplyTarget(None));
            }
            self.dispatch(CoreCommand::SetRoomDraft {
                room_id,
                body: String::new(),
                reply_to_event_id: None,
            });
        }
        cx.notify();
    }

    pub fn send_thread_message(&mut self, root_event_id: String, cx: &mut Context<Self>) {
        let room_id = self.state.active_room_id.clone();
        if room_id.is_empty() {
            return;
        }
        let body = self.thread_composer_input.read(cx).text().to_owned();
        if body.trim().is_empty() {
            return;
        }
        self.next_txn_seq += 1;
        let client_txn_id = format!("ratrix-txn-{}", self.next_txn_seq);

        self.stop_local_typing(cx);
        self.thread_composer_input
            .update(cx, |input, cx| input.clear(cx));
        self.dispatch(CoreCommand::SendMessage {
            room_id,
            client_txn_id,
            body,
            reply_to_event_id: None,
            thread_root_event_id: Some(root_event_id),
        });
    }

    pub fn pick_and_send_attachment(
        &mut self,
        room_id: String,
        thread_root_event_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if room_id.is_empty() {
            return;
        }
        let paths_rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select file to encrypt & send".into()),
        });
        let bg = cx.background_executor().clone();

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths_rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };

            let read_res = bg
                .spawn(async move {
                    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
                    let filename = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("attachment.bin")
                        .to_owned();
                    let mime_type = infer_mime_type(&path);
                    Ok::<_, String>((filename, mime_type, Arc::<[u8]>::from(bytes)))
                })
                .await;

            let _ = this.update(cx, |shell, cx| match read_res {
                Ok((filename, mime_type, bytes)) => {
                    shell.stop_local_typing(cx);
                    shell.dispatch(CoreCommand::SendAttachment {
                        room_id,
                        filename,
                        mime_type,
                        bytes,
                        thread_root_event_id,
                    });
                }
                Err(err) => {
                    tracing::warn!(%err, "Failed to read attachment from disk");
                }
            });
        })
        .detach();
    }

    pub fn request_attachment_save(
        &mut self,
        room_id: String,
        event_id: String,
        filename: String,
        cx: &mut Context<Self>,
    ) {
        let default_dir = std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        let save_rx = cx.prompt_for_new_path(&default_dir, Some(&filename));

        cx.spawn(async move |this, cx| {
            match save_rx.await {
                Ok(Ok(Some(dest_path))) => {
                    let _ = this.update(cx, |shell, cx| {
                        shell
                            .pending_attachment_saves
                            .insert((room_id.clone(), event_id.clone()), dest_path);
                        shell.attachment_downloads.insert(
                            (room_id.clone(), event_id.clone()),
                            AttachmentDownloadStatus::Downloading,
                        );
                        shell.dispatch(CoreCommand::DownloadAttachment { room_id, event_id });
                        cx.notify();
                    });
                }
                Ok(Ok(None)) => {
                    // User cancelled Save-As dialog cleanly.
                }
                _ => {
                    let _ = this.update(cx, |shell, cx| {
                        shell.attachment_downloads.insert(
                            (room_id, event_id),
                            AttachmentDownloadStatus::Failed("Save dialog failed".to_owned()),
                        );
                        shell.desktop_error_notice = Some("Failed opening Save dialog".to_owned());
                        cx.notify();
                    });
                }
            }
        })
        .detach();
    }

    pub fn handle_attachment_downloaded(
        &mut self,
        room_id: String,
        event_id: String,
        filename: String,
        mime_type: String,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        let key = (room_id.clone(), event_id.clone());
        if let Some(path) = self.pending_attachment_saves.remove(&key) {
            self.in_flight_attachment_saves
                .insert(filename.clone(), key.clone());
            self.dispatch_desktop(DesktopCommand::SaveAttachmentToFile {
                path,
                filename: filename.clone(),
                data: Arc::clone(&data),
            });
        }

        if self.pending_audio_play.as_ref() == Some(&key) {
            self.pending_audio_play = None;
            self.audio_playback_error = None;
            self.dispatch_desktop(DesktopCommand::PlayAudioAttachment {
                room_id,
                event_id,
                filename,
                mime_type,
                data,
            });
        }
        cx.notify();
    }

    pub fn toggle_audio_attachment_playback(
        &mut self,
        room_id: String,
        event_id: String,
        cx: &mut Context<Self>,
    ) {
        if let Some(active) = self.active_audio_playback.as_mut() {
            if active.room_id == room_id && active.event_id == event_id {
                active.is_playing = !active.is_playing;
                self.dispatch_desktop(DesktopCommand::TogglePauseAudioAttachment);
                cx.notify();
                return;
            }
        }

        self.audio_playback_error = None;
        self.pending_audio_play = Some((room_id.clone(), event_id.clone()));
        self.dispatch(CoreCommand::DownloadAttachment { room_id, event_id });
        cx.notify();
    }

    pub fn stop_audio_attachment_playback(&mut self, cx: &mut Context<Self>) {
        self.pending_audio_play = None;
        self.active_audio_playback = None;
        self.dispatch_desktop(DesktopCommand::StopAudioAttachment);
        cx.notify();
    }

    pub fn copy_to_clipboard_with_feedback(
        &mut self,
        feedback_key: String,
        text: String,
        cx: &mut Context<Self>,
    ) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.copied_feedback_key = Some(feedback_key.clone());
        self.copied_feedback_generation = self.copied_feedback_generation.wrapping_add(1);
        let gen = self.copied_feedback_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(1500))
                .await;
            let _ = this.update(cx, |shell, cx| {
                if shell.copied_feedback_generation == gen
                    && shell.copied_feedback_key.as_deref() == Some(feedback_key.as_str())
                {
                    shell.copied_feedback_key = None;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn ensure_media_requested(&mut self, mxc_uri: &str) {
        if self.media_assets.mark_fetching_if_absent(mxc_uri) {
            self.dispatch(CoreCommand::FetchPublicMedia {
                mxc_uri: mxc_uri.to_owned(),
            });
        }
    }

    pub fn handle_public_media_loaded(
        &mut self,
        mxc_uri: String,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        self.media_assets.mark_decoding(&mxc_uri);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let decode_res = bg
                .spawn(async move { decode_bytes_to_render_image(&data, 256) })
                .await;
            let _ = this.update(cx, |shell, cx| {
                match decode_res {
                    Ok((render_img, approx_bytes)) => {
                        shell.media_assets.insert_ready(
                            mxc_uri,
                            render_img,
                            approx_bytes,
                            None,
                            cx,
                        );
                    }
                    Err(reason) => {
                        shell.media_assets.mark_failed(&mxc_uri, reason, None, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn handle_public_media_failed(
        &mut self,
        mxc_uri: String,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        self.media_assets.mark_failed(&mxc_uri, reason, None, cx);
        cx.notify();
    }

    pub fn open_account_recovery_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.settings_tab = SettingsTab::Security;
        self.active_modal = Some(ActiveModal::Settings);
        self.sync_mic_meter_streaming();
        self.on_enter_security_settings_tab(cx);
        let focus = self.recovery_key_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    pub fn submit_recover_with_key(&mut self, cx: &mut Context<Self>) {
        let key_raw = self.recovery_key_input.read(cx).text().trim().to_owned();
        self.recovery_key_revealed = false;
        self.recovery_reset_confirm.cancel();
        self.recovery_key_input.update(cx, |inp, cx| {
            inp.set_masked(true, cx);
            inp.clear(cx);
        });
        if key_raw.is_empty() {
            cx.notify();
            return;
        }
        self.dispatch(CoreCommand::RecoverWithKey {
            recovery_key: RedactedSecret::new(key_raw),
        });
        cx.notify();
    }

    pub fn confirm_reset_recovery_key(&mut self, cx: &mut Context<Self>) {
        if let Some(cmd) = self
            .recovery_reset_confirm
            .confirm(self.state.recovery_status.busy)
        {
            self.dispatch(cmd);
            cx.notify();
        }
    }

    pub fn clear_generated_recovery_key(&mut self, cx: &mut Context<Self>) {
        self.dispatch(CoreCommand::ClearGeneratedRecoveryKey);
        cx.notify();
    }

    pub fn handle_recovery_key_generated(
        &mut self,
        _recovery_key: SecretString,
        cx: &mut Context<Self>,
    ) {
        self.settings_tab = SettingsTab::Security;
        self.active_modal = Some(ActiveModal::Settings);
        self.sync_mic_meter_streaming();
        cx.notify();
    }

    pub fn wipe_private_cache(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.private_image_assets.clear_all(Some(window), cx);
        self.sync_timeline_lists();
        self.dispatch(CoreCommand::WipePrivateCache);
        cx.notify();
    }

    pub fn begin_inline_edit(
        &mut self,
        room_id: String,
        event_id: String,
        current_body: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.pending_redact_target = None;
        self.reaction_picker_target = None;
        self.inline_edit_target = Some((room_id, event_id));
        self.inline_edit_input.update(cx, |inp, cx| {
            inp.set_text(current_body, cx);
        });
        let focus = self.inline_edit_input.read(cx).focus_handle(cx);
        window.focus(&focus, cx);
        self.sync_timeline_lists();
        cx.notify();
    }

    pub fn cancel_inline_edit(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        if self.inline_edit_target.take().is_some() {
            self.inline_edit_input.update(cx, |inp, cx| inp.clear(cx));
            self.sync_timeline_lists();
            if let Some(w) = window {
                self.composer_input
                    .update(cx, |input, cx| input.focus(w, cx));
            }
            cx.notify();
        }
    }

    pub fn save_inline_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((room_id, target_event_id)) = self.inline_edit_target.clone() else {
            return;
        };
        let new_body = self.inline_edit_input.read(cx).text().to_owned();
        if new_body.trim().is_empty() {
            return;
        }
        self.inline_edit_target = None;
        self.inline_edit_input.update(cx, |inp, cx| inp.clear(cx));
        self.sync_timeline_lists();
        self.composer_input
            .update(cx, |input, cx| input.focus(window, cx));
        self.dispatch(CoreCommand::EditMessage {
            room_id,
            target_event_id,
            new_body,
        });
        cx.notify();
    }

    pub fn arm_redact_confirmation(
        &mut self,
        room_id: String,
        event_id: String,
        cx: &mut Context<Self>,
    ) {
        self.inline_edit_target = None;
        self.reaction_picker_target = None;
        self.pending_redact_target = Some((room_id, event_id));
        self.sync_timeline_lists();
        cx.notify();
    }

    pub fn cancel_redact_confirmation(&mut self, cx: &mut Context<Self>) {
        if self.pending_redact_target.take().is_some() {
            self.sync_timeline_lists();
            cx.notify();
        }
    }

    pub fn confirm_redact(&mut self, room_id: String, event_id: String, cx: &mut Context<Self>) {
        self.pending_redact_target = None;
        self.sync_timeline_lists();
        self.dispatch(CoreCommand::RedactMessage {
            room_id,
            target_event_id: event_id,
            reason: None,
        });
        cx.notify();
    }

    pub fn toggle_reaction_picker(
        &mut self,
        room_id: String,
        event_id: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let target = (room_id, event_id);
        if self.reaction_picker_target.as_ref() == Some(&target) {
            self.reaction_picker_target = None;
            self.reaction_picker_filter
                .update(cx, |inp, cx| inp.clear(cx));
        } else {
            self.inline_edit_target = None;
            self.pending_redact_target = None;
            self.reaction_picker_target = Some(target);
            self.reaction_picker_filter
                .update(cx, |inp, cx| inp.clear(cx));
            let focus = self.reaction_picker_filter.read(cx).focus_handle(cx);
            window.focus(&focus, cx);
        }
        self.sync_timeline_lists();
        cx.notify();
    }

    pub fn close_reaction_picker(&mut self, cx: &mut Context<Self>) {
        if self.reaction_picker_target.take().is_some() {
            self.reaction_picker_filter
                .update(cx, |inp, cx| inp.clear(cx));
            self.sync_timeline_lists();
            cx.notify();
        }
    }

    pub fn pick_quick_reaction(
        &mut self,
        room_id: String,
        target_event_id: String,
        key: String,
        cx: &mut Context<Self>,
    ) {
        self.reaction_picker_target = None;
        self.reaction_picker_filter
            .update(cx, |inp, cx| inp.clear(cx));
        self.sync_timeline_lists();
        self.dispatch(CoreCommand::ToggleReaction {
            room_id,
            target_event_id,
            key,
        });
        cx.notify();
    }

    pub fn request_private_image_preview(&mut self, room_id: &str, event_id: &str) {
        let key = private_asset_key(room_id, event_id);
        if self.private_image_assets.mark_fetching_if_absent(&key) {
            self.dispatch(CoreCommand::FetchPrivateImagePreview {
                room_id: room_id.to_owned(),
                event_id: event_id.to_owned(),
            });
        }
    }

    pub fn handle_private_image_preview_loaded(
        &mut self,
        room_id: String,
        event_id: String,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        let key = private_asset_key(&room_id, &event_id);
        self.private_image_assets.mark_decoding(&key);
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let decode_res = bg
                .spawn(async move { decode_bytes_to_render_image(&data, 840) })
                .await;
            let _ = this.update(cx, |shell, cx| {
                match decode_res {
                    Ok((render_img, approx_bytes)) => {
                        shell.private_image_assets.insert_ready(
                            key,
                            render_img,
                            approx_bytes,
                            None,
                            cx,
                        );
                    }
                    Err(reason) => {
                        shell
                            .private_image_assets
                            .mark_failed(&key, reason, None, cx);
                    }
                }
                shell.sync_timeline_lists();
                cx.notify();
            });
        })
        .detach();
    }

    pub fn handle_private_image_preview_failed(
        &mut self,
        room_id: String,
        event_id: String,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        let key = private_asset_key(&room_id, &event_id);
        self.private_image_assets
            .mark_failed(&key, reason, None, cx);
        self.sync_timeline_lists();
        cx.notify();
    }

    fn drop_lightbox_state(&mut self, window: Option<&mut Window>, cx: &mut App) -> bool {
        self.lightbox_generation = self.lightbox_generation.wrapping_add(1);
        if let Some(lb) = self.lightbox.take() {
            if let Some(img) = lb.full_image {
                cx.drop_image(img, window);
            }
            return true;
        }
        false
    }

    pub fn open_lightbox(
        &mut self,
        source: LightboxMediaSource,
        filename: String,
        dimensions: Option<(u32, u32)>,
        placeholder_image: Option<Arc<RenderImage>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Exit path 2: replacing an open lightbox drops its previous dedicated full-res image
        // and invalidates any in-flight async decode from the prior generation.
        let _ = self.drop_lightbox_state(Some(window), cx);
        let gen = self.lightbox_generation;
        self.lightbox = Some(LightboxState::new(
            gen,
            source.clone(),
            filename,
            dimensions,
            placeholder_image,
        ));
        self.dispatch(CoreCommand::FetchLightboxImage {
            request_id: gen,
            source,
        });
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    pub fn close_lightbox(&mut self, window: Option<&mut Window>, cx: &mut Context<Self>) {
        // Exit path 1: closing the lightbox drops its dedicated full-res image immediately.
        if self.drop_lightbox_state(window, cx) {
            cx.notify();
        }
    }

    pub fn handle_lightbox_image_loaded(
        &mut self,
        request_id: u64,
        data: Arc<[u8]>,
        cx: &mut Context<Self>,
    ) {
        if !self
            .lightbox
            .as_ref()
            .is_some_and(|lb| lb.generation == request_id)
        {
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let decode_res = bg
                .spawn(async move { decode_bytes_to_render_image(&data, MAX_SOURCE_DIMENSION) })
                .await;
            let _ = this.update(cx, |shell, cx| match decode_res {
                Ok((render_img, approx_bytes)) => {
                    let sz = render_img.size(0);
                    let w = i32::from(sz.width);
                    let h = i32::from(sz.height);
                    let natural_dims = (w > 0 && h > 0).then_some((w as u32, h as u32));
                    if let Some(img_to_drop) = apply_decoded_lightbox_image(
                        &mut shell.lightbox,
                        shell.lightbox_generation,
                        request_id,
                        render_img,
                        approx_bytes,
                        natural_dims,
                    ) {
                        cx.drop_image(img_to_drop, None);
                    }
                    cx.notify();
                }
                Err(reason) => {
                    if apply_lightbox_error(
                        &mut shell.lightbox,
                        shell.lightbox_generation,
                        request_id,
                        reason,
                    ) {
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }

    pub fn handle_lightbox_image_failed(
        &mut self,
        request_id: u64,
        reason: String,
        cx: &mut Context<Self>,
    ) {
        if apply_lightbox_error(
            &mut self.lightbox,
            self.lightbox_generation,
            request_id,
            reason,
        ) {
            cx.notify();
        }
    }

    pub fn handle_lightbox_scroll_wheel(
        &mut self,
        ev: &ScrollEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let (canvas_w, canvas_h) = lightbox_canvas_size(window);
        let Some(lb) = self.lightbox.as_mut() else {
            return;
        };
        let (base_w, base_h) =
            compute_lightbox_base_size(lb.effective_dimensions(), canvas_w, canvas_h);
        let delta_y = f32::from(ev.delta.pixel_delta(px(LIGHTBOX_WHEEL_STEP_PX)).y);
        let cursor_x = f32::from(ev.position.x);
        let cursor_y = f32::from(ev.position.y) - LIGHTBOX_TOOLBAR_HEIGHT;
        if lb.viewport.zoom_at(
            delta_y, cursor_x, cursor_y, base_w, base_h, canvas_w, canvas_h,
        ) {
            cx.notify();
        }
    }

    pub fn start_lightbox_drag(&mut self, pointer_x: f32, pointer_y: f32, cx: &mut Context<Self>) {
        if let Some(lb) = self.lightbox.as_mut() {
            lb.viewport.start_drag(pointer_x, pointer_y);
            cx.notify();
        }
    }

    pub fn update_lightbox_drag(
        &mut self,
        pointer_x: f32,
        pointer_y: f32,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let (canvas_w, canvas_h) = lightbox_canvas_size(window);
        let Some(lb) = self.lightbox.as_mut() else {
            return;
        };
        let (base_w, base_h) =
            compute_lightbox_base_size(lb.effective_dimensions(), canvas_w, canvas_h);
        if lb
            .viewport
            .update_drag(pointer_x, pointer_y, base_w, base_h, canvas_w, canvas_h)
        {
            cx.notify();
        }
    }

    pub fn finish_lightbox_drag(&mut self, cx: &mut Context<Self>) {
        if let Some(lb) = self.lightbox.as_mut() {
            if lb.viewport.finish_drag() {
                cx.notify();
            }
        }
    }

    pub fn reset_lightbox_viewport(&mut self, cx: &mut Context<Self>) {
        if let Some(lb) = self.lightbox.as_mut() {
            if lb.viewport.reset() {
                cx.notify();
            }
        }
    }

    pub fn send_dropped_files(
        &mut self,
        paths: Vec<PathBuf>,
        room_id: String,
        thread_root_event_id: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if room_id.is_empty() || paths.is_empty() {
            return;
        }
        let bg = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let loaded = bg
                .spawn(async move {
                    let mut out = Vec::new();
                    for path in paths.into_iter().take(6) {
                        let Ok(meta) = std::fs::metadata(&path) else {
                            continue;
                        };
                        if !meta.is_file() || meta.len() > MAX_DROPPED_ATTACHMENT_BYTES as u64 {
                            continue;
                        }
                        if let Ok(bytes) = std::fs::read(&path) {
                            let filename = path
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or("attachment.bin")
                                .to_owned();
                            let mime_type = infer_mime_type(&path);
                            out.push((filename, mime_type, Arc::<[u8]>::from(bytes)));
                        }
                    }
                    out
                })
                .await;
            let _ = this.update(cx, |shell, cx| {
                if !loaded.is_empty() {
                    shell.stop_local_typing(cx);
                }
                for (filename, mime_type, bytes) in loaded {
                    shell.dispatch(CoreCommand::SendAttachment {
                        room_id: room_id.clone(),
                        filename,
                        mime_type,
                        bytes,
                        thread_root_event_id: thread_root_event_id.clone(),
                    });
                }
            });
        })
        .detach();
    }

    pub fn submit_start_verification(&mut self, cx: &mut Context<Self>) {
        let raw_user = self
            .verification_form
            .target_user_input
            .read(cx)
            .text()
            .trim()
            .to_owned();
        let target_user = if raw_user.is_empty() {
            match self.state.auth.user_id() {
                Some(me) => me.to_owned(),
                None => return,
            }
        } else {
            raw_user
        };
        let target_device = self
            .verification_form
            .target_device_input
            .read(cx)
            .text()
            .trim()
            .to_owned();

        self.verification_form.force_new_flow = false;
        self.dispatch(CoreCommand::RequestDeviceVerification {
            user_id: target_user,
            device_id: target_device,
        });
        cx.notify();
    }
}

impl Render for RatrixShell {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.telemetry_slot.flush(&mut self.rtc_state);
        let is_logged_in = matches!(self.state.auth, AuthState::LoggedIn(_));
        let layout_label = format!("Layout {}", self.state.layout.code());
        let (sync_label, sync_color) = match self.state.sync {
            SyncLifecycle::Offline => ("Offline", mono_rgb(palette::TEXT_MUTED)),
            SyncLifecycle::Connecting => ("Connecting", semantic_rgb(semantic::WARN_FG)),
            SyncLifecycle::Syncing => ("● Live", semantic_rgb(semantic::OK_FG)),
            SyncLifecycle::Reconnecting => ("Reconnecting", semantic_rgb(semantic::WARN_FG)),
        };
        let connection_health_pill = self
            .rtc_state
            .connection
            .is_active()
            .then(|| self.connection_health_pill.active())
            .flatten();
        let e2ee_state = self.state.e2ee;
        let settings_open = self.is_settings_open();
        let quick_jump_open = self.is_quick_jump_open();
        let show_verification_banner = should_show_verification_banner(
            is_logged_in,
            self.state.active_verification.as_ref(),
            self.is_verification_open(),
        );
        let verification_banner_data = if show_verification_banner {
            self.state.active_verification.as_ref().map(|ver| {
                let initiated_by_us =
                    verification_initiated_by_us(ver, self.state.verification.as_ref());
                let spec = map_verification_phase_ui(&ver.phase, initiated_by_us);
                let is_incoming_request =
                    matches!(ver.phase, VerificationPhase::Requested) && !initiated_by_us;
                let summary = if is_incoming_request {
                    format!("INCOMING VERIFICATION FROM {}...", ver.other_user_id)
                } else {
                    format!(
                        "ACTIVE VERIFICATION WITH {} {}",
                        ver.other_user_id, spec.status_badge
                    )
                };
                let cancel_label = if is_incoming_request {
                    "[DECLINE]"
                } else {
                    "[CANCEL]"
                };
                (ver.flow_id.clone(), summary, cancel_label)
            })
        } else {
            None
        };
        let show_recovery_banner = is_logged_in
            && self.state.recovery_state == RecoveryState::Incomplete
            && !self.state.recovery_banner_dismissed;
        let in_stage_fullscreen = self.is_viewing_stage_fullscreen();
        let incoming_call_banner = is_logged_in
            .then(|| self.state.incoming_call.clone())
            .flatten();
        let call_notice = is_logged_in
            .then(|| self.rtc_state.call_notice.clone())
            .flatten();
        let audio_device_toast = is_logged_in
            .then(|| self.audio_device_toast.notice.clone())
            .flatten();
        let takeover_prompt_overlay = if is_logged_in {
            self.rtc_state
                .pending_takeover_prompt
                .as_ref()
                .map(|prompt| render_call_takeover_confirm_modal(self, prompt, cx))
        } else {
            None
        };
        let lightbox_overlay = self
            .lightbox
            .as_ref()
            .map(|lb| render_lightbox_overlay(lb, window, cx));
        let error_toast = resolve_floating_error_toast(
            is_logged_in,
            self.active_modal,
            self.settings_tab,
            &self.state,
            &self.error_toast,
            self.desktop_error_notice.as_deref(),
        );

        let body_element = if !is_logged_in {
            render_login_screen(self, cx)
        } else if in_stage_fullscreen {
            div()
                .id("stage-fullscreen-theater")
                .flex_1()
                .min_w_0()
                .min_h_0()
                .w_full()
                .flex()
                .flex_col()
                .bg(mono_rgb(palette::BG_VOID))
                .child(render_call_stage(self, None, cx))
                .into_any_element()
        } else {
            match self.state.layout {
                LayoutMode::LayoutA => render_layout_a(self, window, cx),
                LayoutMode::LayoutB => render_layout_b(self, window, cx),
                LayoutMode::LayoutC => render_layout_c(self, window, cx),
            }
        };

        let modal_overlay = match self.active_modal {
            Some(ActiveModal::Settings) => Some(render_settings_modal(self, cx)),
            Some(ActiveModal::QuickJump) => Some(render_quick_jump_modal(self, cx)),
            Some(ActiveModal::Verification) => Some(render_verification_modal(self, cx)),
            Some(ActiveModal::PackManager) => Some(render_pack_manager_modal(self, cx)),
            Some(ActiveModal::DualGpuSetup) => Some(render_gpu_setup_modal(self, cx)),
            Some(ActiveModal::RoomManager) => Some(render_room_modal(self, cx)),
            Some(ActiveModal::DirectMessage) => Some(render_dm_modal(self, cx)),
            Some(ActiveModal::CreateSpace) => Some(render_create_space_modal(self, cx)),
            Some(ActiveModal::SpaceInvite) => Some(render_space_invite_modal(self, cx)),
            Some(ActiveModal::SpaceSettings) => Some(render_space_settings_modal(self, cx)),
            Some(ActiveModal::RoomSettings) => Some(render_room_settings_modal(self, cx)),
            None => None,
        };
        let encoder_rack_overlay =
            (is_logged_in && self.encoder_rack_open).then(|| render_encoder_rack_overlay(self, cx));
        let user_profile_overlay = self
            .user_profile_target
            .as_ref()
            .map(|profile| render_user_profile_modal(self, profile, cx));
        let local_preview_ctx_overlay = render_local_preview_context_menu(self, window, cx);
        let remote_stream_ctx_overlay = render_remote_stream_context_menu(self, window, cx);
        let sidebar_room_ctx_overlay = render_sidebar_room_context_menu(self, window, cx);
        let room_header_actions_overlay = render_room_header_actions_popover(self, window, cx);
        let space_header_actions_overlay = render_space_header_actions_popover(self, window, cx);
        let voice_details_overlay = render_voice_details_popover(self, window, cx);
        let participant_mixer_overlay = render_participant_volume_mixer_popover(self, window, cx);
        let member_action_overlay = render_member_action_popover(self, window, cx);
        let pinned_popover_overlay = render_pinned_messages_popover(self, window, cx);
        let loading_toast = self.state.active_loading_toast();
        let update_toast = self.update_toast.clone();
        let update_banner = if is_logged_in {
            self.update_status
                .available_version
                .as_ref()
                .filter(|v| self.update_banner_dismissed_version.as_deref() != Some(v.as_str()))
                .cloned()
                .map(|ver| {
                    let release_url = self.update_status.release_url.clone().unwrap_or_else(|| {
                        format!("https://github.com/M-K-B-Solutions/Ratrix/releases/tag/{ver}")
                    });
                    (ver, release_url)
                })
        } else {
            None
        };
        let active_top_banner = select_active_top_banner(
            incoming_call_banner.is_some(),
            verification_banner_data.is_some(),
            show_recovery_banner,
            update_banner.is_some(),
            in_stage_fullscreen,
        );
        let toast_bottom = compute_loading_toast_bottom_offset(
            !self.state.active_room_id.is_empty(),
            self.state.active_reply_to_id.is_some(),
            self.state.layout,
            self.state.right_chat_drawer_open,
        );

        div()
            .id("ratrix-root-shell")
            .key_context("RatrixShell")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                cx.stop_propagation();
                this.toggle_settings(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleQuickJump, window, cx| {
                cx.stop_propagation();
                this.toggle_quick_jump(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleRoomSearch, window, cx| {
                cx.stop_propagation();
                this.handle_ctrl_f_shortcut(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseModal, window, cx| {
                cx.stop_propagation();
                this.handle_escape(window, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleStageFullscreen, window, cx| {
                cx.stop_propagation();
                this.toggle_stage_fullscreen(window, cx);
            }))
            .on_action(cx.listener(|this, _: &QuitApp, window, cx| {
                cx.stop_propagation();
                this.quit_application(window, cx);
            }))
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _, cx| {
                if this.lightbox.is_some()
                    && ev.keystroke.key == "0"
                    && !ev.keystroke.modifiers.control
                    && !ev.keystroke.modifiers.alt
                    && !ev.keystroke.modifiers.platform
                {
                    cx.stop_propagation();
                    this.reset_lightbox_viewport(cx);
                }
            }))
            .on_mouse_move(cx.listener(|this, ev: &MouseMoveEvent, window, cx| {
                this.handle_fullscreen_pointer_move(cx);
                if this.lightbox.as_ref().is_some_and(|lb| lb.viewport.dragging) {
                    this.update_lightbox_drag(
                        f32::from(ev.position.x),
                        f32::from(ev.position.y),
                        window,
                        cx,
                    );
                }
                if this.active_resize_drag.is_some() {
                    this.update_active_resize_drag(
                        f32::from(ev.position.x),
                        f32::from(ev.position.y),
                        cx,
                    );
                }
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_lightbox_drag(cx);
                    this.finish_active_resize_drag(cx);
                }),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.finish_lightbox_drag(cx);
                    this.finish_active_resize_drag(cx);
                }),
            )
            .relative()
            .size_full()
            .bg(mono_rgb(palette::BG_BASE))
            .text_color(mono_rgb(palette::TEXT_PRIMARY))
            .flex()
            .flex_col()
            // Razor-thin top status bar (hidden in theater/fullscreen stage mode)
            .when(!in_stage_fullscreen, |shell_div| {
                shell_div.child(
                    div()
                        .h(px(spacing::TOP_STATUS_BAR_HEIGHT))
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_3))
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_b_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_3))
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child("RATRIX"),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child(SharedString::from(layout_label)),
                                )
                                .child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .text_color(sync_color)
                                        .child(sync_label),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_2))
                                .when_some(connection_health_pill, |row, pill_kind| {
                                    row.child(render_connection_health_pill(
                                        "top-bar-connection-health-pill",
                                        pill_kind,
                                    ))
                                })
                                .child(
                                    mono_e2ee_clickable_badge(
                                        "top-bar-e2ee-badge",
                                        e2ee_state,
                                        is_logged_in,
                                    )
                                    .when(is_logged_in, |el| {
                                        el.on_click(cx.listener(|this, _, window, cx| {
                                            this.open_verification(window, cx);
                                        }))
                                    }),
                                )
                                .when(is_logged_in, |row| {
                                    row.child(
                                        mono_toggle_button(
                                            "top-bar-jump-btn",
                                            "[JUMP · ^K]",
                                            quick_jump_open,
                                        )
                                        .on_click(cx.listener(
                                            |this, _, window, cx| {
                                                this.toggle_quick_jump(window, cx);
                                            },
                                        )),
                                    )
                                })
                                .child(
                                    mono_toggle_button(
                                        "top-bar-settings-btn",
                                        "Settings",
                                        settings_open,
                                    )
                                    .on_click(cx.listener(
                                        |this, _, window, cx| {
                                            this.toggle_settings(window, cx);
                                        },
                                    )),
                                ),
                        ),
                )
            })
            // Single priority-ordered top notice bar (`IncomingCall` > `Verification` > `E2eeRecovery` > `UpdateAvailable`)
            .when_some(active_top_banner, |shell_div, selection| {
                let pending_chip = (selection.additional_pending > 0).then(|| {
                    div()
                        .flex_shrink_0()
                        .px(px(spacing::SPACE_1))
                        .py(px(1.0))
                        .bg(mono_rgb(palette::BG_BASE))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_SUBTLE))
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(SharedString::from(format!(
                            "+{}",
                            selection.additional_pending
                        )))
                });

                match selection.active {
                    TopBannerKind::IncomingCall => {
                        let Some(inc) = incoming_call_banner else {
                            return shell_div;
                        };
                        let caller_label = if inc.caller_display_name.trim().is_empty() {
                            inc.caller_user_id.clone()
                        } else {
                            format!("{} ({})", inc.caller_display_name, inc.caller_user_id)
                        };
                        let target_label = if inc.is_direct {
                            format!("INCOMING DM CALL · {caller_label}")
                        } else {
                            format!("INCOMING CALL IN {} · {caller_label}", inc.room_name)
                        };
                        let silenced = inc.silenced;
                        let call_active = self.rtc_state.connection.is_active();
                        shell_div.child(
                            div()
                                .id("incoming-call-banner")
                                .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                                .flex_shrink_0()
                                .bg(semantic_rgb(semantic::OK_BG))
                                .border_b_1()
                                .border_color(semantic_rgb(semantic::OK_BORDER))
                                .child(
                                    div()
                                        .size_full()
                                        .pl(px(spacing::SPACE_3 - 2.0))
                                        .pr(px(spacing::SPACE_3))
                                        .border_l_2()
                                        .border_color(semantic_rgb(semantic::OK_FG))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_3))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(spacing::SPACE_1))
                                                        .bg(semantic_rgb(semantic::OK_BG_HOVER))
                                                        .border_1()
                                                        .border_color(semantic_rgb(
                                                            semantic::OK_BORDER,
                                                        ))
                                                        .text_color(semantic_rgb(semantic::OK_FG))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .child("[INCOMING CALL]"),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                                        .truncate()
                                                        .child(SharedString::from(target_label)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .flex_shrink_0()
                                                .children(pending_chip)
                                                .child(
                                                    mono_cta_button(
                                                        "incoming-call-answer-btn",
                                                        "[ANSWER]",
                                                        !call_active,
                                                    )
                                                    .when(!call_active, |btn| {
                                                        btn.on_click(cx.listener(
                                                            |this, _, window, cx| {
                                                                this.answer_incoming_call(
                                                                    window, cx,
                                                                );
                                                            },
                                                        ))
                                                    }),
                                                )
                                                .child(
                                                    mono_toggle_button(
                                                        "incoming-call-silence-btn",
                                                        if silenced {
                                                            "[SILENCED]"
                                                        } else {
                                                            "[SILENCE]"
                                                        },
                                                        silenced,
                                                    )
                                                    .when(!silenced, |btn| {
                                                        btn.on_click(cx.listener(|this, _, _, cx| {
                                                            this.silence_incoming_call(cx);
                                                        }))
                                                    }),
                                                )
                                                .child(
                                                    semantic_danger_button(
                                                        "incoming-call-decline-btn",
                                                        "[DECLINE]",
                                                        true,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.decline_incoming_call(cx);
                                                    })),
                                                ),
                                        ),
                                ),
                        )
                    }
                    TopBannerKind::Verification => {
                        let Some((flow_id, summary, cancel_label)) = verification_banner_data
                        else {
                            return shell_div;
                        };
                        shell_div.child(
                            div()
                                .id("top-verification-banner")
                                .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                                .flex_shrink_0()
                                .bg(semantic_rgb(semantic::WARN_BG))
                                .border_b_1()
                                .border_color(semantic_rgb(semantic::WARN_BORDER))
                                .child(
                                    div()
                                        .size_full()
                                        .pl(px(spacing::SPACE_3 - 2.0))
                                        .pr(px(spacing::SPACE_3))
                                        .border_l_2()
                                        .border_color(semantic_rgb(semantic::WARN_FG))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_3))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(spacing::SPACE_1))
                                                        .bg(semantic_rgb(semantic::WARN_BG_HOVER))
                                                        .border_1()
                                                        .border_color(semantic_rgb(
                                                            semantic::WARN_BORDER,
                                                        ))
                                                        .text_color(semantic_rgb(semantic::WARN_FG))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .child("[VERIFICATION]"),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                                        .truncate()
                                                        .child(SharedString::from(summary)),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .flex_shrink_0()
                                                .children(pending_chip)
                                                .child(
                                                    mono_cta_button(
                                                        "top-ver-open-btn",
                                                        "[OPEN]",
                                                        true,
                                                    )
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        this.open_verification(window, cx);
                                                    })),
                                                )
                                                .child(
                                                    mono_ghost_button(
                                                        "top-ver-decline-btn",
                                                        cancel_label,
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, _| {
                                                        this.dispatch(
                                                            CoreCommand::CancelVerification {
                                                                flow_id: flow_id.clone(),
                                                            },
                                                        );
                                                    })),
                                                ),
                                        ),
                                ),
                        )
                    }
                    TopBannerKind::E2eeRecovery => shell_div.child(
                        div()
                            .id("top-recovery-banner")
                            .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                            .flex_shrink_0()
                            .bg(semantic_rgb(semantic::WARN_BG))
                            .border_b_1()
                            .border_color(semantic_rgb(semantic::WARN_BORDER))
                            .child(
                                div()
                                    .size_full()
                                    .pl(px(spacing::SPACE_3 - 2.0))
                                    .pr(px(spacing::SPACE_3))
                                    .border_l_2()
                                    .border_color(semantic_rgb(semantic::WARN_FG))
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_3))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(semantic_rgb(semantic::WARN_FG))
                                                    .child("E2EE Recovery"),
                                            )
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_UI_SANS)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                    .overflow_hidden()
                                                    .child("Enter your Recovery Key to restore cross-signing & decrypt older history."),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .flex_shrink_0()
                                            .children(pending_chip)
                                            .child(
                                                mono_cta_button(
                                                    "top-recovery-enter-btn",
                                                    "Restore Key",
                                                    true,
                                                )
                                                .on_click(cx.listener(|this, _, window, cx| {
                                                    this.open_account_recovery_settings(window, cx);
                                                })),
                                            )
                                            .child(
                                                mono_ghost_button(
                                                    "top-recovery-dismiss-btn",
                                                    "Dismiss",
                                                )
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    this.dispatch(
                                                        CoreCommand::DismissRecoveryBanner,
                                                    );
                                                })),
                                            ),
                                    ),
                            ),
                    ),
                    TopBannerKind::UpdateAvailable => {
                        let Some((ver, release_url)) = update_banner else {
                            return shell_div;
                        };
                        let ver_for_dismiss = ver.clone();
                        shell_div.child(
                            div()
                                .id("top-update-banner")
                                .h(px(spacing::RECOVERY_BANNER_HEIGHT))
                                .flex_shrink_0()
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .border_b_1()
                                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                .child(
                                    div()
                                        .size_full()
                                        .pl(px(spacing::SPACE_3 - 2.0))
                                        .pr(px(spacing::SPACE_3))
                                        .border_l_2()
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(spacing::SPACE_3))
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .min_w_0()
                                                .child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(spacing::SPACE_2))
                                                        .py(px(spacing::SPACE_MICRO))
                                                        .bg(mono_rgb(palette::BG_BASE))
                                                        .border_1()
                                                        .border_color(mono_rgb(
                                                            palette::BORDER_STRONG,
                                                        ))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_PRIMARY,
                                                        ))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .child(SharedString::from(format!(
                                                            "[UPDATE {ver}]"
                                                        ))),
                                                )
                                                .child(
                                                    div()
                                                        .font_family(typography::FONT_UI_SANS)
                                                        .text_size(px(typography::TEXT_XS))
                                                        .text_color(mono_rgb(
                                                            palette::TEXT_SECONDARY,
                                                        ))
                                                        .overflow_hidden()
                                                        .child(SharedString::from(format!(
                                                            "A newer Ratrix release ({ver}) is available via {}.",
                                                            self.update_status.install_method_label
                                                        ))),
                                                ),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .flex_shrink_0()
                                                .children(pending_chip)
                                                .child(
                                                    mono_cta_button(
                                                        "top-update-now-btn",
                                                        "[UPDATE]",
                                                        true,
                                                    )
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.trigger_update_action(cx);
                                                    })),
                                                )
                                                .child(
                                                    mono_ghost_button(
                                                        "top-update-notes-btn",
                                                        "[RELEASE NOTES]",
                                                    )
                                                    .on_click(move |_, _, cx| {
                                                        cx.open_url(&release_url);
                                                    }),
                                                )
                                                .child(
                                                    mono_ghost_button(
                                                        "top-update-dismiss-btn",
                                                        "[DISMISS]",
                                                    )
                                                    .on_click(cx.listener(move |this, _, _, cx| {
                                                        this.update_banner_dismissed_version =
                                                            Some(ver_for_dismiss.clone());
                                                        cx.notify();
                                                    })),
                                                ),
                                        ),
                                ),
                        )
                    }
                }
            })
            // Login view OR active switchable layout container
            .child(body_element)
            // Floating bottom-right monochrome toast stack (call/update/error toast above loading toast)
            .when(
                call_notice.is_some()
                    || audio_device_toast.is_some()
                    || error_toast.is_some()
                    || loading_toast.is_some()
                    || update_toast.is_some(),
                |shell_div| {
                shell_div.child(
                    div()
                        .id("floating-toast-stack")
                        .absolute()
                        .bottom(px(toast_bottom))
                        .right(px(spacing::SPACE_4))
                        .flex()
                        .flex_col()
                        .items_end()
                        .gap(px(spacing::SPACE_2))
                        .when_some(audio_device_toast, |stack, notice| {
                            let copy = audio_device_toast_copy(&notice);
                            stack.child(
                                div()
                                    .id("audio-device-toast")
                                    .max_w(px(360.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .flex_col()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .flex()
                                            .items_start()
                                            .justify_between()
                                            .gap(px(spacing::SPACE_2))
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(spacing::SPACE_2))
                                                    .child(
                                                        div()
                                                            .flex_shrink_0()
                                                            .px(px(spacing::SPACE_1))
                                                            .bg(mono_rgb(palette::PURE_WHITE))
                                                            .text_color(mono_rgb(palette::INVERT_FG))
                                                            .font_family(typography::FONT_TABULAR_MONO)
                                                            .text_size(px(typography::TEXT_2XS))
                                                            .font_weight(FontWeight::BOLD)
                                                            .child("[AUDIO]"),
                                                    )
                                                    .child(
                                                        div()
                                                            .min_w_0()
                                                            .flex_1()
                                                            .font_family(typography::FONT_TABULAR_MONO)
                                                            .text_size(px(typography::TEXT_XS))
                                                            .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                            .child(SharedString::from(copy.message)),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .id("audio-device-toast-dismiss-btn")
                                                    .cursor_pointer()
                                                    .flex_shrink_0()
                                                    .w(px(18.0))
                                                    .h(px(18.0))
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                    .hover(|s| {
                                                        s.bg(mono_rgb(palette::BG_HOVER))
                                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                                    })
                                                    .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        cx.stop_propagation();
                                                        this.audio_device_toast.dismiss();
                                                        cx.notify();
                                                    }))
                                                    .child(
                                                        div()
                                                            .font_family(typography::FONT_TABULAR_MONO)
                                                            .text_size(px(typography::TEXT_XS))
                                                            .line_height(px(typography::TEXT_XS))
                                                            .child("×"),
                                                    ),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_end()
                                            .gap(px(spacing::SPACE_2))
                                            .child(
                                                div()
                                                    .id("audio-device-toast-secondary-btn")
                                                    .cursor_pointer()
                                                    .px(px(spacing::SPACE_2))
                                                    .py(px(spacing::SPACE_1))
                                                    .bg(mono_rgb(palette::BG_BASE))
                                                    .border_1()
                                                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .hover(|s| {
                                                        s.bg(mono_rgb(palette::BG_HOVER))
                                                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                                    })
                                                    .active(|s| s.bg(mono_rgb(palette::BG_VOID)))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.handle_audio_device_toast_action(
                                                            AudioDeviceToastAction::Secondary,
                                                            window,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(copy.secondary_label),
                                            )
                                            .child(
                                                div()
                                                    .id("audio-device-toast-primary-btn")
                                                    .cursor_pointer()
                                                    .px(px(spacing::SPACE_2))
                                                    .py(px(spacing::SPACE_1))
                                                    .bg(mono_rgb(palette::PURE_WHITE))
                                                    .border_1()
                                                    .border_color(mono_rgb(palette::PURE_WHITE))
                                                    .text_color(mono_rgb(palette::INVERT_FG))
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .hover(|s| {
                                                        s.bg(mono_rgb(palette::TEXT_PRIMARY))
                                                    })
                                                    .active(|s| s.bg(mono_rgb(palette::TEXT_SECONDARY)))
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.handle_audio_device_toast_action(
                                                            AudioDeviceToastAction::Primary,
                                                            window,
                                                            cx,
                                                        );
                                                    }))
                                                    .child(copy.primary_label),
                                            ),
                                    ),
                            )
                        })
                        .when_some(call_notice, |stack, notice_msg| {
                            stack.child(
                                div()
                                    .id("call-notice-toast")
                                    .max_w(px(360.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_2))
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .px(px(spacing::SPACE_1))
                                                    .bg(mono_rgb(palette::PURE_WHITE))
                                                    .text_color(mono_rgb(palette::INVERT_FG))
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_2XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .child("[CALL]"),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .child(SharedString::from(notice_msg)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("call-notice-dismiss-btn")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(mono_rgb(palette::BG_HOVER))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                            })
                                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.dismiss_call_notice(cx);
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::TEXT_XS))
                                                    .child("×"),
                                            ),
                                    ),
                            )
                        })
                        .when_some(update_toast, |stack, info_msg| {
                            stack.child(
                                div()
                                    .id("update-status-toast")
                                    .max_w(px(360.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .pt(px(spacing::SPACE_MICRO))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                            .child(SharedString::from(info_msg)),
                                    )
                                    .child(
                                        div()
                                            .id("update-toast-dismiss-btn")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(mono_rgb(palette::BG_HOVER))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                            })
                                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.update_toast = None;
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::TEXT_XS))
                                                    .child("×"),
                                            ),
                                    ),
                            )
                        })
                        .when_some(error_toast, |stack, err_msg| {
                            let err_for_dismiss = err_msg.clone();
                            stack.child(
                                div()
                                    .id("error-status-toast")
                                    .max_w(px(340.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(semantic_rgb(semantic::DANGER_BG))
                                    .border_1()
                                    .border_color(semantic_rgb(semantic::DANGER_BORDER))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .pt(px(spacing::SPACE_MICRO))
                                            .flex()
                                            .items_start()
                                            .gap(px(spacing::SPACE_1))
                                            .child(
                                                div()
                                                    .flex_shrink_0()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(semantic_rgb(semantic::DANGER_FG))
                                                    .child("[ERROR]"),
                                            )
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .flex_1()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                                    .child(SharedString::from(err_msg)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .id("error-toast-dismiss-btn")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(mono_rgb(palette::BG_HOVER))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                            })
                                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.error_toast.dismiss(&err_for_dismiss);
                                                this.desktop_error_notice = None;
                                                this.dispatch(CoreCommand::DismissError);
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::TEXT_XS))
                                                    .child("×"),
                                            ),
                                    ),
                            )
                        })
                        .when_some(loading_toast, |stack, status_text| {
                            stack.child(
                                div()
                                    .id("loading-status-toast")
                                    .max_w(px(320.0))
                                    .px(px(spacing::SPACE_3))
                                    .py(px(spacing::SPACE_2))
                                    .bg(mono_rgb(palette::BG_ELEVATED))
                                    .border_1()
                                    .border_color(mono_rgb(palette::BORDER_STRONG))
                                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| {
                                        cx.stop_propagation();
                                    })
                                    .flex()
                                    .items_start()
                                    .justify_between()
                                    .gap(px(spacing::SPACE_2))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .flex_1()
                                            .pt(px(spacing::SPACE_MICRO))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_XS))
                                            .line_height(px(typography::LINE_HEIGHT_COMPACT))
                                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                            .child(SharedString::from(status_text)),
                                    )
                                    .child(
                                        div()
                                            .id("loading-toast-dismiss-btn")
                                            .cursor_pointer()
                                            .flex_shrink_0()
                                            .w(px(18.0))
                                            .h(px(18.0))
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .hover(|s| {
                                                s.bg(mono_rgb(palette::BG_HOVER))
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                            })
                                            .active(|s| s.bg(mono_rgb(palette::BG_BASE)))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.dispatch(CoreCommand::DismissLoadingToast);
                                            }))
                                            .child(
                                                div()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .line_height(px(typography::TEXT_XS))
                                                    .child("×"),
                                            ),
                                    ),
                            )
                        }),
                )
            })
            // Floating Encoder Rack / Audio Mixer / Soundboard overlay
            .children(encoder_rack_overlay)
            // Optional sharp Neo-Brutalist modal overlay
            .children(modal_overlay)
            // Optional compact monochrome User Profile Card overlay
            .children(user_profile_overlay)
            // Optional monochrome right-click context menu for local screenshare preview
            .children(local_preview_ctx_overlay)
            // Optional monochrome right-click context menu for main-stage remote screenshare
            .children(remote_stream_ctx_overlay)
            // Optional monochrome right-click context menu for sidebar rooms & DMs
            .children(sidebar_room_ctx_overlay)
            // Optional monochrome [...] Room Actions popover
            .children(room_header_actions_overlay)
            // Optional monochrome [*] Space Actions popover
            .children(space_header_actions_overlay)
            // Optional monochrome Voice Connection Details popover
            .children(voice_details_overlay)
            // Optional monochrome Per-User Volume Mixer popover
            .children(participant_mixer_overlay)
            // Optional monochrome Room Member Action popover
            .children(member_action_overlay)
            // Optional monochrome Pinned Messages popover
            .children(pinned_popover_overlay)
            // Optional monochrome other-device call takeover confirmation dialog
            .children(takeover_prompt_overlay)
            // Optional full-viewport monochrome Image Lightbox overlay (topmost layer)
            .children(lightbox_overlay)
    }
}

fn render_call_takeover_confirm_modal(
    shell: &RatrixShell,
    prompt: &UiCallTakeoverPrompt,
    cx: &mut Context<RatrixShell>,
) -> gpui::AnyElement {
    let room_name = shell
        .state
        .rooms
        .iter()
        .find(|r| r.id == prompt.room_id)
        .map(|r| r.name.clone())
        .filter(|n| !n.trim().is_empty())
        .unwrap_or_else(|| prompt.room_id.clone());
    let devices_line = if prompt.other_device_ids.is_empty() {
        None
    } else {
        Some(format!(
            "Active device(s): {}",
            prompt.other_device_ids.join(", ")
        ))
    };
    let room_id_confirm = prompt.room_id.clone();

    div()
        .id("call-takeover-confirm-backdrop")
        .occlude()
        .absolute()
        .inset_0()
        .bg(modal_scrim_bg())
        .flex()
        .items_center()
        .justify_center()
        .px(px(spacing::SPACE_4))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, _, cx| {
                this.cancel_takeover_call(cx);
            }),
        )
        .child(
            div()
                .id("call-takeover-confirm-modal")
                .w(px(460.0))
                .max_w_full()
                .bg(mono_rgb(palette::BG_ELEVATED))
                .border_1()
                .border_color(mono_rgb(palette::BORDER_BRIGHT))
                .shadow(tactile_hard_shadow(palette::BORDER_STRONG))
                .p(px(spacing::SPACE_4))
                .flex()
                .flex_col()
                .gap(px(spacing::SPACE_3))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            div()
                                .px(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::PURE_WHITE))
                                .text_color(mono_rgb(palette::INVERT_FG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child("[CALL ACTIVE ON ANOTHER DEVICE]"),
                        )
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .truncate()
                                .child(SharedString::from(room_name)),
                        ),
                )
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_SM))
                        .text_color(mono_rgb(palette::PURE_WHITE))
                        .child(SharedString::from(prompt.message.clone())),
                )
                .when_some(devices_line, |col, dev_str| {
                    col.child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(dev_str)),
                    )
                })
                .child(
                    div()
                        .font_family(typography::FONT_UI_SANS)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child("Taking over will connect this device and yield the call on the other device."),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_end()
                        .gap(px(spacing::SPACE_2))
                        .child(
                            mono_ghost_button("call-takeover-cancel-btn", "Cancel")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.cancel_takeover_call(cx);
                                })),
                        )
                        .child(
                            mono_cta_button(
                                "call-takeover-confirm-btn",
                                "Take Over Call",
                                true,
                            )
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.confirm_takeover_call(room_id_confirm.clone(), cx);
                            })),
                        ),
                ),
        )
        .into_any_element()
}

fn sync_coordinator_ringtone(coord: &mut ForegroundCoordinator) {
    let logged_in = matches!(coord.latest_state.auth, AuthState::LoggedIn(_));
    if !logged_in {
        coord.outgoing_ringing_room_id = None;
    }
    let call_active = coord.latest_rtc_state.connection.is_active();
    if !call_active || !coord.latest_rtc_state.participants.is_empty() {
        coord.outgoing_ringing_room_id = None;
    }
    let outgoing = coord.outgoing_ringing_room_id.is_some()
        && coord.outgoing_ringing_room_id.as_deref()
            == coord.latest_rtc_state.active_room_id.as_deref();
    let desired = if logged_in {
        resolve_desired_ringtone(
            coord.latest_state.incoming_call.as_ref(),
            call_active,
            outgoing,
            coord.latest_rtc_state.participants.len(),
        )
    } else {
        None
    };
    if desired != coord.active_ringtone {
        coord.active_ringtone = desired;
        match desired {
            Some(kind) => coord
                .desktop_bridge
                .send(DesktopCommand::StartRingtone { kind }),
            None => coord.desktop_bridge.send(DesktopCommand::StopRingtone),
        }
    }
}

/// Schedules (or cancels) the foreground 300 ms debounce timer for outgoing remote video
/// viewport visibility and dimension updates.
fn schedule_remote_viewport_debounce(cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let next_deadline = cx
        .global::<ForegroundCoordinator>()
        .viewport_aggregator
        .next_deadline();
    let Some(deadline) = next_deadline else {
        cx.global_mut::<ForegroundCoordinator>()
            .viewport_debounce_task = None;
        return;
    };
    let delay = deadline.saturating_duration_since(Instant::now());
    let gen = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.viewport_debounce_generation = coord.viewport_debounce_generation.wrapping_add(1);
        coord.viewport_debounce_generation
    };
    let bg = cx.background_executor().clone();
    let task = cx.spawn(async move |cx: &mut AsyncApp| {
        if !delay.is_zero() {
            bg.timer(delay).await;
        }
        cx.update(|cx| {
            flush_due_remote_viewport_updates(gen, cx);
        });
    });
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_debounce_task = Some(task);
}

fn flush_due_remote_viewport_updates(expected_gen: u64, cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let (updates, rtc_bridge) = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        if coord.viewport_debounce_generation != expected_gen {
            return;
        }
        coord.viewport_debounce_task = None;
        let updates = coord.viewport_aggregator.flush_due(Instant::now());
        (updates, coord.rtc_bridge.clone())
    };
    for update in updates {
        rtc_bridge.send(RtcViewCommand::UpdateRemoteVideoViewport {
            participant_id: update.participant_id,
            track_id: update.track_id,
            visible: update.visible,
            width: update.width,
            height: update.height,
        });
    }
    schedule_remote_viewport_debounce(cx);
}

fn report_main_viewport_visibility(
    stream_key: Option<(String, String)>,
    visible: bool,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_aggregator
        .set_main_visibility(stream_key, visible, Instant::now());
    schedule_remote_viewport_debounce(cx);
}

fn report_main_viewport_bounds(
    stream_key: (String, String),
    width: u32,
    height: u32,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_aggregator
        .set_main_bounds(&stream_key, width, height, Instant::now());
    schedule_remote_viewport_debounce(cx);
}

fn report_popout_viewport_visibility(
    stream_key: Option<(String, String)>,
    visible: bool,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_aggregator
        .set_popout_visibility(stream_key, visible, Instant::now());
    schedule_remote_viewport_debounce(cx);
}

fn report_popout_viewport_bounds(
    stream_key: (String, String),
    width: u32,
    height: u32,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    cx.global_mut::<ForegroundCoordinator>()
        .viewport_aggregator
        .set_popout_bounds(&stream_key, width, height, Instant::now());
    schedule_remote_viewport_debounce(cx);
}

/// Closes the active pop-out screenshare window without triggering automatic dock-back or app quit.
pub(crate) fn close_popout_window_internally(cx: &mut App) -> Option<(String, String)> {
    if !cx.has_global::<ForegroundCoordinator>() {
        return None;
    }
    let (handle, key) = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        let handle = coord.popout_window.take();
        let key = coord.popped_out_stream_key.take();
        if let Some(h) = handle {
            coord.internally_closing_popouts.insert(h.window_id());
        }
        coord.maybe_emit_perf_state();
        (handle, key)
    };
    report_popout_viewport_visibility(None, false, cx);
    if let Some(handle) = handle {
        let _ = handle.update(cx, |view, window, cx| {
            view.clear_gpu_resources(Some(window), cx);
            window.remove_window();
        });
    }
    key
}

/// Dispatches shutdown commands and `cx.quit()` at most once across app-quit paths.
fn dispatch_app_quit_shutdown(cx: &mut App) {
    if !cx.has_global::<ForegroundCoordinator>() {
        cx.quit();
        return;
    }
    let to_dispatch = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.quitting = true;
        coord.active_ringtone = None;
        coord.maybe_emit_perf_state();
        if coord.quit_dispatched {
            None
        } else {
            coord.quit_dispatched = true;
            Some((coord.rtc_bridge.clone(), coord.desktop_bridge.clone()))
        }
    };
    if let Some((rtc_bridge, desktop_bridge)) = to_dispatch {
        rtc_bridge.send(RtcViewCommand::Shutdown);
        desktop_bridge.send(DesktopCommand::StopRingtone);
        desktop_bridge.send(DesktopCommand::Shutdown);
        cx.quit();
    }
}

/// Unsubscribes from a remote screenshare directly through `ForegroundCoordinator` when the
/// main window is hidden in tray or its handle is stale/dead.
fn unsubscribe_remote_stream_without_main(
    pid: String,
    tid: String,
    clear_stale_main: bool,
    cx: &mut App,
) {
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let coord = cx.global_mut::<ForegroundCoordinator>();
    if clear_stale_main {
        coord.active_window = None;
        coord.main_window_visible = false;
        coord.publish_tray_state();
    }
    coord
        .attached_video_streams
        .remove(&(pid.clone(), tid.clone()));
    coord
        .viewport_aggregator
        .untrack_stream(&(pid.clone(), tid.clone()));
    coord
        .rtc_bridge
        .send(RtcViewCommand::SetRemoteScreenshareWatching {
            participant_id: pid,
            video_track_id: tid,
            subscribed: false,
        });
    coord.maybe_emit_perf_state();
    schedule_remote_viewport_debounce(cx);
}

/// Unified pre-close preparation for hiding the main window to the system tray (used by both
/// main-window `X` when `minimize_to_tray_on_close && tray_available` and tray `"Hide to Tray"`).
///
/// Intentionally preserves any live pop-out screenshare window and `coord.popped_out_stream_key`.
fn prepare_main_window_hide_to_tray(
    shell: &mut RatrixShell,
    window: &mut Window,
    cx: &mut Context<RatrixShell>,
) {
    let captured_bounds = window.window_bounds();
    if cx.has_global::<ForegroundCoordinator>() {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.saved_window_geometry =
            SavedMainWindowGeometry::capture(captured_bounds, coord.saved_window_geometry.size);
        coord.stage_fullscreen = false;
    }
    shell.flush_main_room_draft();
    // Clears ONLY main-window GPU resources (`media_assets`, `private_image_assets`, and main
    // `video_viewport`); live pop-out `StreamPopoutView` textures and frame pump stay untouched.
    shell.clear_gpu_resources(Some(window), cx);
}

/// Hides the main window to the system tray when hide-to-tray is enabled and available, keeping
/// any active pop-out screenshare window alive.
fn hide_main_window_to_tray(cx: &mut App) {
    let Some((active_window, can_hide)) = cx
        .try_global::<ForegroundCoordinator>()
        .map(|coord| (coord.active_window, coord.can_hide_to_tray()))
    else {
        return;
    };
    if !can_hide {
        return;
    }
    let Some(handle) = active_window else {
        return;
    };
    let updated = handle.update(cx, |shell, window, cx| {
        prepare_main_window_hide_to_tray(shell, window, cx);
        window.remove_window();
    });
    if updated.is_err() && cx.has_global::<ForegroundCoordinator>() {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.active_window = None;
        coord.main_window_visible = false;
        coord.publish_tray_state();
        coord.maybe_emit_perf_state();
    }
}

/// Docks the active pop-out screenshare stream back into the main Call Stage.
/// If the main window is hidden in tray or dead, reopens & focuses it with that stream docked.
pub(crate) fn dock_back_popout_window(cx: &mut App) {
    let key = close_popout_window_internally(cx);
    let main_window = cx
        .try_global::<ForegroundCoordinator>()
        .and_then(|c| c.active_window);
    let updated_main = main_window.is_some_and(|main_handle| {
        main_handle
            .update(cx, |shell, window, cx| {
                shell.popped_out_stream_key = None;
                if let Some(k) = key.as_ref() {
                    if shell.available_video_streams.contains(k) {
                        shell.active_video_stream = Some(k.clone());
                    }
                }
                shell.sync_video_viewport_visibility(window, cx);
                window.activate_window();
                cx.notify();
            })
            .is_ok()
    });
    if resolve_popout_dock_back_action(updated_main) == PopoutDockBackAction::ReopenMainWindow {
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            if main_window.is_some() {
                coord.active_window = None;
                coord.main_window_visible = false;
            }
            coord.preferred_active_video_stream = key;
        }
        open_or_focus_main_window(cx, None);
    }
}

/// Closes the pop-out screenshare window and unsubscribes from its remote video track.
#[allow(dead_code)]
pub(crate) fn stop_watching_popout_window(cx: &mut App) {
    stop_watching_popout_stream(None, cx);
}

/// Closes the pop-out screenshare window and always sends
/// `SetRemoteScreenshareWatching { subscribed: false }`, even when `active_window` is `None` or
/// `main_handle.update(...)` returns `Err`.
pub(crate) fn stop_watching_popout_stream(fallback_key: Option<(String, String)>, cx: &mut App) {
    let Some((pid, tid)) = close_popout_window_internally(cx).or(fallback_key) else {
        return;
    };
    let main_window = cx
        .try_global::<ForegroundCoordinator>()
        .and_then(|c| c.active_window);
    let updated_main = main_window.is_some_and(|main_handle| {
        let pid_clone = pid.clone();
        let tid_clone = tid.clone();
        main_handle
            .update(cx, |shell, window, cx| {
                shell.popped_out_stream_key = None;
                shell.set_remote_video_watching(pid_clone, tid_clone, false, window, cx);
            })
            .is_ok()
    });
    if resolve_popout_stop_watching_action(updated_main)
        == PopoutStopWatchingAction::UnsubscribeDirectlyAndClearStaleMain
    {
        unsubscribe_remote_stream_without_main(pid, tid, main_window.is_some(), cx);
    }
}

fn open_or_replace_stream_popout(key: (String, String), display_name: String, cx: &mut App) {
    let _ = close_popout_window_internally(cx);
    if !cx.has_global::<ForegroundCoordinator>() {
        return;
    }
    let (frames, rtc_state, rtc_bridge, always_on_top_fn) = {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        let Some(frames) = coord.attached_video_streams.get(&key).cloned() else {
            return;
        };
        coord.popped_out_stream_key = Some(key.clone());
        coord.maybe_emit_perf_state();
        (
            frames,
            Arc::clone(&coord.latest_rtc_state),
            coord.rtc_bridge.clone(),
            coord.always_on_top_fn.clone(),
        )
    };

    let always_on_top_support = resolve_always_on_top_support(
        cfg!(target_os = "windows"),
        cfg!(target_os = "linux"),
        cx.compositor_name(),
    );
    let title = format_popout_window_title(&display_name);
    let bounds = Bounds::centered(
        None,
        size(px(POPOUT_DEFAULT_WIDTH), px(POPOUT_DEFAULT_HEIGHT)),
        cx,
    );
    let window_options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(title.into()),
            ..Default::default()
        }),
        kind: gpui::WindowKind::Normal,
        app_id: Some(POPOUT_WINDOW_APP_ID.to_owned()),
        window_min_size: Some(size(px(POPOUT_MIN_WIDTH), px(POPOUT_MIN_HEIGHT))),
        focus: true,
        show: true,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        ..Default::default()
    };

    let key_for_build = key.clone();
    let open_task = cx.open_window(window_options, move |window, cx| {
        let key_for_vis = key_for_build.clone();
        let view = cx.new(|cx| {
            StreamPopoutView::new(
                key_for_build.clone(),
                display_name,
                frames,
                rtc_state,
                rtc_bridge,
                always_on_top_support,
                always_on_top_fn,
                Some(Arc::new(report_popout_viewport_bounds)),
                window,
                cx,
            )
        });
        let popout_vis_sub = window.observe_window_visibility(move |visibility, _window, cx| {
            let visible = visibility == WindowVisibility::Visible;
            report_popout_viewport_visibility(Some(key_for_vis.clone()), visible, cx);
        });
        view.update(cx, |v, _| {
            v._subscriptions.push(popout_vis_sub);
        });
        report_popout_viewport_visibility(
            Some(key_for_build),
            window.visibility() == WindowVisibility::Visible,
            cx,
        );
        let weak_view = view.downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            if let Some(ent) = weak_view.upgrade() {
                ent.update(cx, |view, cx| {
                    view.clear_gpu_resources(Some(window), cx);
                });
            }
            true
        });
        view
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = open_task.await;
        cx.update(|cx| {
            if !cx.has_global::<ForegroundCoordinator>() {
                return;
            }
            match result {
                Ok(handle) => {
                    let still_wanted = cx
                        .global::<ForegroundCoordinator>()
                        .popped_out_stream_key
                        .as_ref()
                        == Some(&key);
                    if !still_wanted {
                        cx.global_mut::<ForegroundCoordinator>()
                            .internally_closing_popouts
                            .insert(handle.window_id());
                        let _ = handle.update(cx, |view, window, cx| {
                            view.clear_gpu_resources(Some(window), cx);
                            window.remove_window();
                        });
                        return;
                    }
                    cx.global_mut::<ForegroundCoordinator>().popout_window = Some(handle);
                }
                Err(err) => {
                    tracing::error!(?err, "Failed to open pop-out screenshare window");
                    let main_window = {
                        let coord = cx.global_mut::<ForegroundCoordinator>();
                        if coord.popped_out_stream_key.as_ref() == Some(&key) {
                            coord.popped_out_stream_key = None;
                        }
                        coord.maybe_emit_perf_state();
                        coord.active_window
                    };
                    if let Some(main_handle) = main_window {
                        let _ = main_handle.update(cx, |shell, window, cx| {
                            if shell.popped_out_stream_key.as_ref() == Some(&key) {
                                shell.popped_out_stream_key = None;
                            }
                            shell.sync_video_viewport_visibility(window, cx);
                            cx.notify();
                        });
                    }
                }
            }
        });
    })
    .detach();
}

pub(crate) fn main_window_options(window_bounds: WindowBounds) -> WindowOptions {
    WindowOptions {
        window_bounds: Some(window_bounds),
        titlebar: Some(TitlebarOptions {
            title: Some("Ratrix".into()),
            ..Default::default()
        }),
        app_id: Some(MAIN_WINDOW_APP_ID.to_owned()),
        focus: true,
        show: true,
        is_movable: true,
        is_resizable: true,
        is_minimizable: true,
        ..Default::default()
    }
}

fn open_or_focus_main_window(cx: &mut App, mut activation_token: Option<String>) {
    let (existing, already_opening, saved_geometry) = {
        let Some(coord) = cx.try_global::<ForegroundCoordinator>() else {
            return;
        };
        (
            coord.active_window,
            coord.opening_window,
            coord.saved_window_geometry,
        )
    };

    if let Some(handle) = existing {
        let mut token_for_activate = activation_token.take();
        let updated = handle.update(cx, |_, window, cx| {
            let is_visible = window.visibility() == WindowVisibility::Visible;
            let is_focused = window.is_window_active();
            match resolve_show_window_action(true, is_visible, is_focused) {
                ShowWindowAction::NoopAlreadyFocused => {
                    if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                        coord.stage_activation_token(None);
                    }
                }
                ShowWindowAction::ActivateExisting => {
                    if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                        coord.stage_activation_token(token_for_activate.take());
                    }
                    window.activate_window();
                    if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                        coord.stage_activation_token(None);
                    }
                }
                ShowWindowAction::OpenNew => {}
            }
        });
        if updated.is_ok() {
            return;
        }
        // Existing handle is stale/dead: clear it and recreate the main window below.
        if cx.has_global::<ForegroundCoordinator>() {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.active_window = None;
            coord.main_window_visible = false;
            coord.publish_tray_state();
        }
        activation_token = token_for_activate;
    }

    if already_opening {
        if activation_token.is_some() {
            if let Some(coord) = cx.try_global::<ForegroundCoordinator>() {
                coord.stage_activation_token(activation_token);
            }
        }
        return;
    }

    {
        let coord = cx.global_mut::<ForegroundCoordinator>();
        coord.opening_window = true;
        coord.stage_activation_token(activation_token);
    }

    let window_bounds = saved_geometry.to_window_bounds(cx);
    let window_options = main_window_options(window_bounds);

    let open_task = cx.open_window(window_options, |window, cx| {
        let (
            initial_state,
            initial_rtc_state,
            initial_mic_meter,
            initial_video_streams,
            initial_popped_out_stream_key,
            preferred_active_video_stream,
            initial_settings_tab,
            initial_telemetry_hud_expanded,
            diagnostic_log_path,
            initial_audio_warning,
            initial_outgoing_ringing_room_id,
            initial_active_ringtone,
            ui_bridge,
            rtc_bridge,
            tray_available,
            session_bootstrap,
            desktop_bridge,
            initial_update_status,
            update_bridge,
        ) = {
            let coord = cx.global_mut::<ForegroundCoordinator>();
            (
                Arc::clone(&coord.latest_state),
                {
                    if let Some(telemetry) = coord.latest_telemetry.take() {
                        Arc::make_mut(&mut coord.latest_rtc_state).telemetry = telemetry;
                    }
                    Arc::clone(&coord.latest_rtc_state)
                },
                coord.latest_mic_meter,
                coord.attached_video_streams.clone(),
                coord.popped_out_stream_key.clone(),
                coord.preferred_active_video_stream.take(),
                coord.initial_settings_tab.take(),
                std::mem::take(&mut coord.initial_telemetry_hud_expanded),
                coord.diagnostic_log_path.clone(),
                coord.screenshare_audio_warning.clone(),
                coord.outgoing_ringing_room_id.clone(),
                coord.active_ringtone,
                coord.ui_bridge.clone(),
                coord.rtc_bridge.clone(),
                coord.desktop_bridge.tray_available,
                coord.session_bootstrap.clone(),
                coord.desktop_bridge.clone(),
                coord.update_status.clone(),
                coord.update_bridge.clone(),
            )
        };

        cx.activate(false);
        let shell = cx.new(|cx| {
            let mut shell = RatrixShell::new(
                initial_state,
                initial_rtc_state,
                initial_mic_meter,
                &initial_video_streams,
                initial_popped_out_stream_key,
                preferred_active_video_stream,
                ui_bridge,
                rtc_bridge,
                desktop_bridge,
                tray_available,
                session_bootstrap,
                window,
                cx,
            );
            shell.screenshare_audio_warning = initial_audio_warning;
            shell.outgoing_ringing_room_id = initial_outgoing_ringing_room_id;
            shell.active_ringtone = initial_active_ringtone;
            shell.update_status = initial_update_status;
            shell.update_bridge = update_bridge;
            shell.diagnostic_log_path = diagnostic_log_path;
            if let Some(inc) = shell.state.incoming_call.clone() {
                shell.schedule_incoming_call_expiry_timer(
                    inc.event_id,
                    inc.room_id,
                    inc.expires_at_ms,
                    cx,
                );
            }
            if initial_telemetry_hud_expanded {
                shell.telemetry_hud_expanded = true;
            }
            if let Some(tab) = initial_settings_tab {
                shell.open_settings_tab(tab, window, cx);
            }
            shell
        });
        let weak_shell = shell.downgrade();
        let visibility_weak = shell.downgrade();
        let this_window_id = window.window_handle().window_id();
        let visibility_sub = window.observe_window_visibility(move |visibility, window, cx| {
            let hidden = visibility == WindowVisibility::Hidden;
            if let Some(shell_ent) = visibility_weak.upgrade() {
                shell_ent.update(cx, |shell, cx| {
                    if hidden {
                        shell.flush_main_room_draft();
                    }
                    shell.set_main_window_hidden(hidden, window, cx);
                });
            }
            if cx.has_global::<ForegroundCoordinator>() {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                if coord
                    .active_window
                    .is_some_and(|h| h.window_id() == this_window_id)
                {
                    coord.main_window_visible = !hidden;
                    coord.publish_tray_state();
                }
            }
        });
        let activation_sub = shell.update(cx, |_shell, cx| {
            cx.observe_window_activation(window, |shell, window, cx| {
                let active = window.is_window_active();
                shell.set_main_window_active(active, cx);
            })
        });
        shell.update(cx, |shell, _| {
            shell._subscriptions.push(visibility_sub);
            shell._subscriptions.push(activation_sub);
        });
        window.on_window_should_close(cx, move |window, cx| {
            let Some(coord) = cx.try_global::<ForegroundCoordinator>() else {
                return true;
            };
            let minimize_to_tray = coord.latest_state.system.minimize_to_tray_on_close;
            let tray_available = coord.desktop_bridge.tray_available;
            let quitting = coord.quitting;
            let action = resolve_window_close_action(minimize_to_tray, tray_available, quitting);
            tracing::info!(
                minimize_to_tray,
                tray_available,
                quitting,
                popout_open = coord.popout_window.is_some(),
                action = action.as_str(),
                "Main window close requested"
            );
            match action {
                WindowCloseAction::Minimize => {
                    // Suspend main-window viewport uploads while minimized;
                    // any active pop-out window keeps its own VideoViewport live.
                    if let Some(shell_ent) = weak_shell.upgrade() {
                        shell_ent.update(cx, |shell, cx| {
                            shell.set_main_window_hidden(true, window, cx);
                        });
                    }
                    if cx.has_global::<ForegroundCoordinator>() {
                        let coord = cx.global_mut::<ForegroundCoordinator>();
                        coord.main_window_visible = false;
                        coord.publish_tray_state();
                    }
                    window.minimize_window();
                    false
                }
                WindowCloseAction::HideToTray => {
                    // Unified hide-to-tray path: preserves live pop-out window and stream key.
                    if let Some(shell_ent) = weak_shell.upgrade() {
                        shell_ent.update(cx, |shell, cx| {
                            prepare_main_window_hide_to_tray(shell, window, cx);
                        });
                    }
                    true
                }
                WindowCloseAction::Quit => {
                    if let Some(shell_ent) = weak_shell.upgrade() {
                        shell_ent.update(cx, |shell, cx| {
                            shell.flush_main_room_draft();
                            shell.cancel_main_room_draft();
                            shell.popped_out_stream_key = None;
                            shell.clear_gpu_resources(Some(window), cx);
                        });
                    }
                    if should_close_popout_on_main_window_close(action) {
                        let _ = close_popout_window_internally(cx);
                    }
                    if cx.has_global::<ForegroundCoordinator>() {
                        let coord = cx.global_mut::<ForegroundCoordinator>();
                        coord.quitting = true;
                        coord.maybe_emit_perf_state();
                    }
                    true
                }
            }
        });

        shell
    });

    cx.spawn(async move |cx: &mut AsyncApp| {
        let result = open_task.await;
        cx.update(|cx| {
            if !cx.has_global::<ForegroundCoordinator>() {
                return;
            }
            let coord = cx.global_mut::<ForegroundCoordinator>();
            coord.opening_window = false;
            coord.stage_activation_token(None);
            match result {
                Ok(window_handle) => {
                    coord.active_window = Some(window_handle);
                    coord.main_window_visible = true;
                    coord.publish_tray_state();
                    coord.maybe_emit_perf_state();
                }
                Err(err) => {
                    tracing::error!(?err, "Failed to open primary Ratrix GPUI window");
                    coord.main_window_visible = false;
                    coord.publish_tray_state();
                }
            }
        });
    })
    .detach();
}

/// Text antialiasing applied to the whole app at startup.
#[cfg(any(target_os = "linux", test))]
fn app_text_rendering_mode() -> gpui::TextRenderingMode {
    #[cfg(target_os = "linux")]
    return gpui::TextRenderingMode::Grayscale;
    #[cfg(not(target_os = "linux"))]
    gpui::TextRenderingMode::PlatformDefault
}

#[cfg(test)]
mod text_rendering_tests {
    #[cfg(target_os = "linux")]
    #[test]
    fn linux_uses_grayscale_text_antialiasing() {
        assert_eq!(
            super::app_text_rendering_mode(),
            gpui::TextRenderingMode::Grayscale
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_keeps_the_platform_default_text_antialiasing() {
        assert_eq!(
            super::app_text_rendering_mode(),
            gpui::TextRenderingMode::PlatformDefault
        );
    }
}

/// Sums `unread_count` across all rooms that are not `RoomNotificationMode::Muted`.
pub fn compute_unmuted_unread_total(state: &AppState) -> u32 {
    state
        .rooms
        .iter()
        .filter(|r| {
            r.is_invited
                || state.room_notification_mode_for(&r.id)
                    != ratrix_core::RoomNotificationMode::Muted
        })
        .map(|r| r.unread_count)
        .fold(0, u32::saturating_add)
}

fn build_tray_tooltip(state: &AppState) -> String {
    let user = state.auth.user_id().unwrap_or("offline");
    format!("Ratrix ({user}) {}", state.e2ee.tag())
}

fn build_tray_update(state: &AppState, window_visible: bool, can_hide_to_tray: bool) -> TrayUpdate {
    TrayUpdate {
        tooltip: build_tray_tooltip(state),
        unread_count: compute_unmuted_unread_total(state),
        window_visible,
        can_hide_to_tray,
        logged_in: matches!(state.auth, AuthState::LoggedIn(_)),
    }
}

/// Launches the foreground GPUI event loop and opens the primary Ratrix desktop window.
pub fn run_app(
    initial_state: AppState,
    ui_bridge: UiBridge,
    desktop_bridge: DesktopBridge,
    rtc_bridge: RtcViewBridge,
    initial_rtc_state: UiRtcState,
    session_bootstrap: SessionBootstrapInfo,
    foreground_tray_init: Option<ForegroundTrayInit>,
) {
    run_app_with_options(
        initial_state,
        ui_bridge,
        desktop_bridge,
        rtc_bridge,
        initial_rtc_state,
        session_bootstrap,
        foreground_tray_init,
        ShellLaunchOptions::default(),
    );
}

/// Launches the foreground GPUI event loop with explicit [`ShellLaunchOptions`].
#[allow(clippy::too_many_arguments)]
pub fn run_app_with_options(
    initial_state: AppState,
    ui_bridge: UiBridge,
    desktop_bridge: DesktopBridge,
    rtc_bridge: RtcViewBridge,
    initial_rtc_state: UiRtcState,
    session_bootstrap: SessionBootstrapInfo,
    foreground_tray_init: Option<ForegroundTrayInit>,
    options: ShellLaunchOptions,
) {
    run_app_with_updater(
        initial_state,
        ui_bridge,
        desktop_bridge,
        rtc_bridge,
        initial_rtc_state,
        session_bootstrap,
        foreground_tray_init,
        options,
        None,
        None,
    );
}

/// Launches the foreground GPUI event loop with [`ShellLaunchOptions`] and an optional update notifier bridge.
#[allow(clippy::too_many_arguments)]
pub fn run_app_with_updater(
    initial_state: AppState,
    ui_bridge: UiBridge,
    desktop_bridge: DesktopBridge,
    rtc_bridge: RtcViewBridge,
    initial_rtc_state: UiRtcState,
    session_bootstrap: SessionBootstrapInfo,
    foreground_tray_init: Option<ForegroundTrayInit>,
    options: ShellLaunchOptions,
    initial_update_status: Option<UpdateUiStatus>,
    update_bridge: Option<UpdateUiBridge>,
) {
    // Explicit quit mode prevents GPUI from auto-calling `cx.quit()` when the last window closes
    // while hiding to the system tray (GPUI's default is `LastWindowClosed` on Linux and Windows).
    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .run(move |cx: &mut App| {
        #[cfg(target_os = "linux")]
        cx.set_text_rendering_mode(app_text_rendering_mode());
        cx.bind_keys([
            KeyBinding::new("ctrl-k", ToggleQuickJump, None),
            KeyBinding::new("ctrl-n", QuickSwitcherNext, Some("QuickSwitcher")),
            KeyBinding::new("ctrl-p", QuickSwitcherPrev, Some("QuickSwitcher")),
            KeyBinding::new("ctrl-f", ToggleRoomSearch, None),
            KeyBinding::new("ctrl-,", OpenSettings, None),
            KeyBinding::new("escape", CloseModal, None),
            KeyBinding::new("f11", ToggleStageFullscreen, None),
            KeyBinding::new("ctrl-q", QuitApp, None),
        ]);
        bind_text_input_keys(cx);

        // Builds the Windows `!Send` tray here, on GPUI's foreground thread, where it stays.
        let tray = ForegroundTraySlot::install(foreground_tray_init);
        let mut desktop_bridge = desktop_bridge;
        desktop_bridge.tray_available = tray.resolve_tray_available(desktop_bridge.tray_available);

        let evt_rx = ui_bridge.evt_rx.clone();
        let desktop_evt_rx = desktop_bridge.evt_rx.clone();
        let rtc_evt_rx = rtc_bridge.evt_rx.clone();
        let update_evt_rx = update_bridge.as_ref().map(|b| b.evt_rx.clone());

        let mut initial_viewport_aggregator = RemoteViewportAggregator::default();
        let now_init = Instant::now();
        for key in options.initial_video_streams.keys() {
            initial_viewport_aggregator.track_stream(key.clone(), now_init);
        }

        cx.set_global(ForegroundCoordinator {
            latest_state: Arc::new(initial_state),
            latest_rtc_state: Arc::new(initial_rtc_state),
            latest_telemetry: None,
            latest_mic_meter: options.initial_mic_meter,
            screenshare_audio_warning: ScreenshareAudioWarningState::default(),
            attached_video_streams: options.initial_video_streams,
            outgoing_ringing_room_id: None,
            active_ringtone: None,
            active_window: None,
            main_window_visible: false,
            popout_window: None,
            popped_out_stream_key: None,
            preferred_active_video_stream: None,
            internally_closing_popouts: HashSet::new(),
            always_on_top_fn: options.window_always_on_top_fn,
            activation_token_sink: options.activation_token_sink,
            perf_state_emitter: PerfStateEmitter::new(options.perf_state_sink),
            stage_fullscreen: false,
            opening_window: false,
            saved_window_geometry: SavedMainWindowGeometry::from_default_size(
                options.window_width,
                options.window_height,
            ),
            initial_settings_tab: options.initial_settings_tab,
            initial_telemetry_hud_expanded: options.initial_telemetry_hud_expanded,
            diagnostic_log_path: options.diagnostic_log_path,
            quitting: false,
            quit_dispatched: false,
            ui_bridge,
            desktop_bridge,
            rtc_bridge,
            session_bootstrap,
            update_status: initial_update_status.unwrap_or_default(),
            update_bridge,
            tray,
            viewport_aggregator: initial_viewport_aggregator,
            viewport_debounce_generation: 0,
            viewport_debounce_task: None,
        });
        cx.global_mut::<ForegroundCoordinator>()
            .maybe_emit_perf_state();

        // Remove the tray icon on the foreground thread before GPUI tears down, so Windows never
        // keeps a ghost `Shell_NotifyIconW` entry and the `!Send` handle never leaves this thread.
        cx.on_app_quit(|cx| {
            if cx.has_global::<ForegroundCoordinator>() {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                coord.quitting = true;
                coord.maybe_emit_perf_state();
                coord.tray.shutdown();
            }
            async {}
        })
        .detach();

        // App-level fallbacks when window focus is `None`; view-handled actions call `cx.stop_propagation()` to stay single-fire.
        cx.on_action(|_: &ToggleQuickJump, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.toggle_quick_jump(window, cx);
                });
            }
        });
        cx.on_action(|_: &ToggleRoomSearch, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.handle_ctrl_f_shortcut(window, cx);
                });
            }
        });
        cx.on_action(|_: &OpenSettings, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.toggle_settings(window, cx);
                });
            }
        });
        cx.on_action(|_: &CloseModal, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.handle_escape(window, cx);
                });
            }
        });
        cx.on_action(|_: &ToggleStageFullscreen, cx| {
            if let Some(handle) = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window)
            {
                let _ = handle.update(cx, |shell, window, cx| {
                    shell.toggle_stage_fullscreen(window, cx);
                });
            }
        });
        cx.on_action(|_: &QuitApp, cx| {
            let active_window = cx
                .try_global::<ForegroundCoordinator>()
                .and_then(|c| c.active_window);
            if let Some(handle) = active_window {
                let updated = handle.update(cx, |shell, window, cx| {
                    shell.quit_application(window, cx);
                });
                if updated.is_ok() {
                    return;
                }
            }
            let _ = close_popout_window_internally(cx);
            dispatch_app_quit_shutdown(cx);
        });

        // App-level CoreEvent pump: stays alive even with zero open GPUI windows when hidden in tray.
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(event) = evt_rx.recv_async().await {
                match event {
                    CoreEvent::StateChanged(next_state) => {
                        cx.update(|cx| {
                            if matches!(next_state.auth, AuthState::LoggedOut) {
                                let _ = close_popout_window_internally(cx);
                            }
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                if matches!(next_state.auth, AuthState::LoggedOut) {
                                    coord.attached_video_streams.clear();
                                    coord.viewport_aggregator.clear();
                                    coord.viewport_debounce_task = None;
                                    coord.outgoing_ringing_room_id = None;
                                    coord.popped_out_stream_key = None;
                                    coord.preferred_active_video_stream = None;
                                }
                                coord.latest_state = Arc::clone(&next_state);
                                if coord.active_window.is_none() {
                                    sync_coordinator_ringtone(coord);
                                }
                                coord.publish_tray_state();
                                coord.maybe_emit_perf_state();
                                coord.active_window
                            };

                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.apply_state_snapshot(next_state, window, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::AttachmentDownloaded {
                        room_id,
                        event_id,
                        filename,
                        mime_type,
                        data,
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_attachment_downloaded(
                                        room_id, event_id, filename, mime_type, data, cx,
                                    );
                                });
                            }
                        });
                    }
                    CoreEvent::DesktopNotification {
                        room_id,
                        room_name,
                        sender,
                        summary,
                    } => {
                        cx.update(|cx| {
                            let active_win = cx.global::<ForegroundCoordinator>().active_window;
                            let window_open_and_active = active_win
                                .and_then(|h| {
                                    h.update(cx, |_, window, _| window.is_window_active()).ok()
                                })
                                .unwrap_or(false);
                            let coord = cx.global::<ForegroundCoordinator>();
                            if should_emit_desktop_notification(
                                coord.latest_state.system.desktop_notifications,
                                window_open_and_active,
                                &coord.latest_state.active_room_id,
                                &room_id,
                            ) {
                                let is_dm = coord
                                    .latest_state
                                    .rooms
                                    .iter()
                                    .find(|r| r.id == room_id)
                                    .is_some_and(|r| r.is_direct);
                                coord.desktop_bridge.send(DesktopCommand::SendNotification {
                                    room_id,
                                    room_name: if is_dm { String::new() } else { room_name },
                                    sender,
                                    summary,
                                });
                            }
                        });
                    }
                    CoreEvent::ErrorOccurred { scope, message } => {
                        tracing::warn!(%scope, %message, "Core error surfaced to UI");
                        if scope == "soundboard" {
                            cx.update(|cx| {
                                let active_window = cx
                                    .try_global::<ForegroundCoordinator>()
                                    .and_then(|c| c.active_window);
                                if let Some(handle) = active_window {
                                    let _ = handle.update(cx, |shell, _window, cx| {
                                        shell.handle_soundboard_error(message, cx);
                                    });
                                }
                            });
                        }
                    }
                    CoreEvent::PublicMediaLoaded { mxc_uri, data, .. } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_public_media_loaded(mxc_uri, data, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::PublicMediaFailed { mxc_uri, reason } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_public_media_failed(mxc_uri, reason, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::OpenBrowserUrl { url } => {
                        if is_allowed_browser_url(&url) {
                            cx.update(|cx| {
                                cx.open_url(&url);
                            });
                        }
                    }
                    CoreEvent::RecoveryKeyGenerated { recovery_key } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_recovery_key_generated(recovery_key, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::PrivateImagePreviewLoaded {
                        room_id,
                        event_id,
                        data,
                        ..
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_private_image_preview_loaded(
                                        room_id, event_id, data, cx,
                                    );
                                });
                            }
                        });
                    }
                    CoreEvent::PrivateImagePreviewFailed {
                        room_id,
                        event_id,
                        reason,
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_private_image_preview_failed(
                                        room_id, event_id, reason, cx,
                                    );
                                });
                            }
                        });
                    }
                    CoreEvent::LightboxImageLoaded {
                        request_id, data, ..
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_lightbox_image_loaded(request_id, data, cx);
                                });
                            }
                        });
                    }
                    CoreEvent::LightboxImageFailed { request_id, reason } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_lightbox_image_failed(request_id, reason, cx);
                                });
                            }
                        });
                    }
                }
            }
        })
        .detach();

        // App-level RtcViewEvent pump: stays alive even while hidden in tray so active calls keep state & tracks.
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(event) = rtc_evt_rx.recv_async().await {
                match event {
                    RtcViewEvent::StateChanged(next_rtc) => {
                        cx.update(|cx| {
                            let call_inactive = !next_rtc.connection.is_active();
                            if call_inactive {
                                let _ = close_popout_window_internally(cx);
                            }
                            let (active_window, popout_window) = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                if call_inactive {
                                    coord.attached_video_streams.clear();
                                    coord.viewport_aggregator.clear();
                                    coord.viewport_debounce_task = None;
                                } else if next_rtc.active_screenshare.is_none() {
                                    coord
                                        .attached_video_streams
                                        .remove(&local_preview_stream_key());
                                }
                                coord.latest_rtc_state = Arc::clone(&next_rtc);
                                coord.latest_telemetry = None;
                                coord
                                    .screenshare_audio_warning
                                    .sync_with_rtc_state(&next_rtc);
                                if coord.active_window.is_none() {
                                    sync_coordinator_ringtone(coord);
                                }
                                coord.maybe_emit_perf_state();
                                (coord.active_window, coord.popout_window)
                            };
                            if let Some(popout_handle) = popout_window {
                                let rtc_for_popout = Arc::clone(&next_rtc);
                                let _ = popout_handle.update(cx, |view, window, cx| {
                                    view.apply_rtc_state(rtc_for_popout, window, cx);
                                });
                            }
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.apply_rtc_state_snapshot(next_rtc, window, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::TelemetryTick(telemetry) => {
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.latest_telemetry = Some(telemetry.clone());
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.apply_rtc_telemetry(telemetry, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::MicLevelUpdated(meter) => {
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.latest_mic_meter = meter;
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.apply_mic_meter(meter, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::RemoteVideoTrackAttached {
                        participant_id,
                        track_id,
                        frames,
                    } => {
                        cx.update(|cx| {
                            let key = (participant_id, track_id);
                            let (active_window, popout_window) = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord
                                    .attached_video_streams
                                    .insert(key.clone(), frames.clone());
                                coord
                                    .viewport_aggregator
                                    .track_stream(key.clone(), Instant::now());
                                coord.maybe_emit_perf_state();
                                let forward = should_forward_attach_to_popout(
                                    &key,
                                    coord.popped_out_stream_key.as_ref(),
                                    coord.popout_window.is_some(),
                                );
                                let popout = if forward { coord.popout_window } else { None };
                                (coord.active_window, popout)
                            };
                            // The main shell defers (`DeferPoppedOut`); without this the open
                            // pop-out keeps rendering the dead receiver from before reconnect.
                            if let Some(popout_handle) = popout_window {
                                let popout_frames = frames.clone();
                                let _ = popout_handle.update(cx, |view, window, cx| {
                                    view.reattach_stream(popout_frames, window, cx);
                                });
                            }
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.attach_remote_video_stream(key, frames, window, cx);
                                });
                            }
                            schedule_remote_viewport_debounce(cx);
                        });
                    }
                    RtcViewEvent::RemoteVideoTrackDetached {
                        participant_id,
                        track_id,
                    } => {
                        cx.update(|cx| {
                            let key = (participant_id, track_id);
                            let (active_window, fallback, closed_popout) = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.attached_video_streams.remove(&key);
                                coord.viewport_aggregator.untrack_stream(&key);
                                let matches_popout =
                                    coord.popped_out_stream_key.as_ref() == Some(&key);
                                let fb = coord
                                    .attached_video_streams
                                    .iter()
                                    .find(|(k, _)| !is_local_preview_stream_key(k))
                                    .or_else(|| coord.attached_video_streams.iter().next())
                                    .map(|(k, v)| (k.clone(), v.clone()));
                                coord.maybe_emit_perf_state();
                                (coord.active_window, fb, matches_popout)
                            };
                            if closed_popout {
                                let _ = close_popout_window_internally(cx);
                            }
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    if closed_popout {
                                        shell.popped_out_stream_key = None;
                                    }
                                    shell.detach_remote_video_stream(&key, fallback, window, cx);
                                });
                            }
                            schedule_remote_viewport_debounce(cx);
                        });
                    }
                    RtcViewEvent::LocalScreensharePreviewAttached { frames } => {
                        cx.update(|cx| {
                            let key = local_preview_stream_key();
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.attached_video_streams.insert(key, frames.clone());
                                coord.maybe_emit_perf_state();
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.attach_local_screenshare_preview(frames, window, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::LocalScreensharePreviewDetached => {
                        cx.update(|cx| {
                            let key = local_preview_stream_key();
                            let (active_window, fallback) = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.attached_video_streams.remove(&key);
                                let fb = coord
                                    .attached_video_streams
                                    .iter()
                                    .find(|(k, _)| !is_local_preview_stream_key(k))
                                    .map(|(k, v)| (k.clone(), v.clone()));
                                coord.maybe_emit_perf_state();
                                (coord.active_window, fb)
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.detach_local_screenshare_preview(fallback, window, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::SoundboardPlaybackStarted {
                        shortcode,
                        sender_user_id,
                        duration_ms,
                        ..
                    } => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_soundboard_playback_started(
                                        shortcode,
                                        sender_user_id,
                                        duration_ms,
                                        cx,
                                    );
                                });
                            }
                        });
                    }
                    RtcViewEvent::CallNotice { message, .. } => {
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                let mut updated = (*coord.latest_rtc_state).clone();
                                updated.call_notice = Some(message);
                                coord.latest_rtc_state = Arc::new(updated);
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    let mut updated = (*shell.rtc_state).clone();
                                    updated.call_notice = shell
                                        .rtc_state
                                        .call_notice
                                        .clone()
                                        .or_else(|| {
                                            cx.try_global::<ForegroundCoordinator>()
                                                .and_then(|c| c.latest_rtc_state.call_notice.clone())
                                        });
                                    shell.rtc_state = Arc::new(updated);
                                    cx.notify();
                                });
                            }
                        });
                    }
                    RtcViewEvent::AudioDeviceNotice(notice) => {
                        cx.update(|cx| {
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|c| c.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_audio_device_notice(notice, cx);
                                });
                            }
                        });
                    }
                    RtcViewEvent::ErrorOccurred { scope, message } => {
                        tracing::warn!(%scope, %message, "RTC error surfaced to UI");
                        cx.update(|cx| {
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord
                                    .screenshare_audio_warning
                                    .on_rtc_error(&scope, &message);
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.handle_rtc_error(&scope, &message, cx);
                                });
                            }
                        });
                    }
                }
            }
        })
        .detach();

        // App-level UpdateUiEvent pump: keeps update status & terminal-fallback toast in sync.
        if let Some(update_evt_rx) = update_evt_rx {
            cx.spawn(async move |cx: &mut AsyncApp| {
                while let Ok(event) = update_evt_rx.recv_async().await {
                    cx.update(|cx| match event {
                        UpdateUiEvent::StatusUpdated(status) => {
                            let status = *status;
                            let active_window = {
                                let coord = cx.global_mut::<ForegroundCoordinator>();
                                coord.update_status = status.clone();
                                coord.active_window
                            };
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, _window, cx| {
                                    shell.update_status = status;
                                    cx.notify();
                                });
                            }
                        }
                        UpdateUiEvent::TerminalLaunchResult { launched, .. } => {
                            if !launched {
                                let active_window = cx
                                    .try_global::<ForegroundCoordinator>()
                                    .and_then(|c| c.active_window);
                                if let Some(handle) = active_window {
                                    let _ = handle.update(cx, |shell, _window, cx| {
                                        shell.update_toast = Some(
                                            "Update command copied to clipboard (no terminal emulator found)."
                                                .to_owned(),
                                        );
                                        cx.notify();
                                    });
                                }
                            }
                        }
                        UpdateUiEvent::RequestAppQuit => {
                            let _ = close_popout_window_internally(cx);
                            let active_window = cx
                                .try_global::<ForegroundCoordinator>()
                                .and_then(|coord| coord.active_window);
                            if let Some(handle) = active_window {
                                let _ = handle.update(cx, |shell, window, cx| {
                                    shell.flush_main_room_draft();
                                    shell.cancel_main_room_draft();
                                    shell.clear_gpu_resources(Some(window), cx);
                                });
                            }
                            dispatch_app_quit_shutdown(cx);
                        }
                    });
                }
            })
            .detach();
        }

        // App-level DesktopEvent pump: restores or hides window from system tray or quits cleanly.
        cx.spawn(async move |cx: &mut AsyncApp| {
            while let Ok(event) = desktop_evt_rx.recv_async().await {
                cx.update(|cx| match event {
                    DesktopEvent::ShowWindow { activation_token } => {
                        open_or_focus_main_window(cx, activation_token);
                    }
                    DesktopEvent::HideWindow => {
                        hide_main_window_to_tray(cx);
                    }
                    DesktopEvent::QuitRequested => {
                        let _ = close_popout_window_internally(cx);
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|coord| coord.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, window, cx| {
                                shell.flush_main_room_draft();
                                shell.cancel_main_room_draft();
                                shell.clear_gpu_resources(Some(window), cx);
                            });
                        }
                        dispatch_app_quit_shutdown(cx);
                    }
                    DesktopEvent::AttachmentSaved { filename, .. } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                if let Some(key) =
                                    shell.in_flight_attachment_saves.remove(&filename)
                                {
                                    shell
                                        .attachment_downloads
                                        .insert(key, AttachmentDownloadStatus::Saved(filename));
                                }
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::AttachmentSaveFailed { filename, reason } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                if let Some(key) =
                                    shell.in_flight_attachment_saves.remove(&filename)
                                {
                                    shell.attachment_downloads.insert(
                                        key,
                                        AttachmentDownloadStatus::Failed(reason.clone()),
                                    );
                                }
                                shell.desktop_error_notice =
                                    Some(format!("Save failed for {filename}: {reason}"));
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::SpaceAvatarFileLoaded {
                        space_id,
                        data,
                        mime_type,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                let space_still_exists = shell
                                    .state
                                    .spaces
                                    .iter()
                                    .any(|s| s.id == space_id && !s.is_synthetic_dm_bucket);
                                if !space_still_exists {
                                    return;
                                }
                                shell.dispatch(CoreCommand::UpdateSpaceAvatar {
                                    space_id: space_id.clone(),
                                    data,
                                    mime_type,
                                });
                                if shell.space_settings_form.logic.space_id == space_id {
                                    shell.space_settings_form.logic.profile_error = None;
                                    shell.space_settings_form.logic.avatar_notice =
                                        Some("Space avatar update sent.".to_owned());
                                }
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::SpaceAvatarFileReadFailed { space_id, reason } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                if shell.space_settings_form.logic.space_id == space_id {
                                    shell.space_settings_form.logic.avatar_notice = None;
                                    shell.space_settings_form.logic.profile_error = Some(reason);
                                    cx.notify();
                                }
                            });
                        }
                    }
                    DesktopEvent::AudioPlaybackProgress {
                        room_id,
                        event_id,
                        is_playing,
                        position_ms,
                        duration_ms,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.active_audio_playback = Some(ActiveAudioPlaybackState {
                                    room_id,
                                    event_id,
                                    is_playing,
                                    position_ms,
                                    duration_ms,
                                });
                                cx.notify();
                            });
                        }
                    }
                    DesktopEvent::AudioPlaybackFinished {
                        room_id,
                        event_id,
                        error,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ =
                                handle.update(cx, |shell, _window, cx| {
                                    if shell.active_audio_playback.as_ref().is_some_and(|a| {
                                        a.room_id == room_id && a.event_id == event_id
                                    }) {
                                        shell.active_audio_playback = None;
                                    }
                                    if let Some(err) = error {
                                        shell.desktop_error_notice = Some(err.clone());
                                        shell.audio_playback_error = Some((room_id, event_id, err));
                                    }
                                    cx.notify();
                                });
                        }
                    }
                    DesktopEvent::AttachmentsStaged { attachments } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_attachments_staged(attachments, cx);
                            });
                        }
                    }
                    DesktopEvent::AttachmentStageFailed { errors } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_attachment_stage_failed(errors, cx);
                            });
                        }
                    }
                    DesktopEvent::VoiceNoteRecordingProgress {
                        elapsed_ms,
                        peak_level,
                        preview_bars,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_voice_note_progress(
                                    elapsed_ms,
                                    peak_level,
                                    preview_bars,
                                    cx,
                                );
                            });
                        }
                    }
                    DesktopEvent::VoiceNoteRecorded {
                        filename,
                        mime_type,
                        duration_ms,
                        waveform,
                        data,
                    } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_voice_note_recorded(
                                    filename,
                                    mime_type,
                                    duration_ms,
                                    waveform,
                                    data,
                                    cx,
                                );
                            });
                        }
                    }
                    DesktopEvent::VoiceNoteRecordingCancelled => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_voice_note_cancelled(cx);
                            });
                        }
                    }
                    DesktopEvent::VoiceNoteRecordingFailed { message } => {
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.on_voice_note_failed(message, cx);
                            });
                        }
                    }
                    DesktopEvent::OpenPathFailed {
                        path_display,
                        reason,
                    } => {
                        tracing::warn!(
                            path = %path_display,
                            reason = %reason,
                            "Desktop open-path request failed"
                        );
                        let active_window = cx
                            .try_global::<ForegroundCoordinator>()
                            .and_then(|c| c.active_window);
                        if let Some(handle) = active_window {
                            let _ = handle.update(cx, |shell, _window, cx| {
                                shell.desktop_error_notice =
                                    Some(format!("Could not open {path_display}: {reason}"));
                                cx.notify();
                            });
                        }
                    }
                });
            }
        })
        .detach();

        cx.on_window_closed(|cx, closed_window_id| {
            if !cx.has_global::<ForegroundCoordinator>() {
                return;
            }
            let (plan, main_handle, ui_bridge, minimize_to_tray, tray_available, quitting) = {
                let coord = cx.global_mut::<ForegroundCoordinator>();
                let active_window_id = coord.active_window.map(|h| h.window_id());
                let popout_window_id = coord.popout_window.map(|h| h.window_id());
                let minimize_to_tray = coord.latest_state.system.minimize_to_tray_on_close;
                let tray_available = coord.desktop_bridge.tray_available;
                let quitting = coord.quitting;
                let plan = resolve_window_closed_by_id(
                    closed_window_id,
                    active_window_id,
                    popout_window_id,
                    coord.popped_out_stream_key.clone(),
                    &mut coord.internally_closing_popouts,
                    coord.opening_window,
                    minimize_to_tray,
                    tray_available,
                    quitting,
                );
                if plan.clear_active_window {
                    coord.active_window = None;
                    coord.main_window_visible = false;
                    coord.stage_fullscreen = false;
                    coord
                        .viewport_aggregator
                        .set_main_visibility(None, false, Instant::now());
                }
                if plan.clear_popout_window {
                    coord.popout_window = None;
                    coord
                        .viewport_aggregator
                        .set_popout_visibility(None, false, Instant::now());
                }
                if plan.clear_popped_out_stream_key {
                    coord.popped_out_stream_key = None;
                }
                if plan.publish_tray_hidden {
                    coord.main_window_visible = false;
                    coord.publish_tray_state();
                }
                if plan.clear_active_window || plan.clear_popped_out_stream_key {
                    coord.maybe_emit_perf_state();
                }
                (
                    plan,
                    coord.active_window,
                    coord.ui_bridge.clone(),
                    minimize_to_tray,
                    tray_available,
                    quitting,
                )
            };

            let mut need_post_stale_main_cleanup = false;
            match plan.popout_disposition {
                PopoutCloseDisposition::NotPopout | PopoutCloseDisposition::Internal => {}
                PopoutCloseDisposition::DockBackIntoMain { key } => {
                    let docked = main_handle.is_some_and(|handle| {
                        let key_for_dock = key.clone();
                        handle
                            .update(cx, |shell, window, cx| {
                                shell.popped_out_stream_key = None;
                                if let Some(ref k) = key_for_dock {
                                    if shell.available_video_streams.contains(k) {
                                        shell.active_video_stream = Some(k.clone());
                                    }
                                }
                                shell.sync_video_viewport_visibility(window, cx);
                                cx.notify();
                            })
                            .is_ok()
                    });
                    if !docked {
                        // Main window died concurrently: stop watching instead of leaking decode.
                        if let Some((pid, tid)) = key {
                            unsubscribe_remote_stream_without_main(
                                pid,
                                tid,
                                main_handle.is_some(),
                                cx,
                            );
                        } else if main_handle.is_some() {
                            let coord = cx.global_mut::<ForegroundCoordinator>();
                            coord.active_window = None;
                            coord.main_window_visible = false;
                            coord.publish_tray_state();
                        }
                        need_post_stale_main_cleanup = true;
                    }
                }
                PopoutCloseDisposition::StopWatchingOrphaned { key } => {
                    if let Some((pid, tid)) = key {
                        unsubscribe_remote_stream_without_main(pid, tid, false, cx);
                    }
                }
            }

            if plan.clear_active_window || plan.clear_popout_window {
                schedule_remote_viewport_debounce(cx);
            }

            if plan.close_popout_for_quit {
                let _ = close_popout_window_internally(cx);
            }

            if plan.clear_active_window {
                tracing::info!(
                    minimize_to_tray,
                    tray_available,
                    quitting,
                    action = if plan.quit_app { "quit" } else { "hide_to_tray" },
                    "Main window closed"
                );
            }

            if plan.wipe_private_ram_cache {
                ui_bridge.send(CoreCommand::WipePrivateRamCache);
            }

            let should_quit = plan.quit_app
                || (need_post_stale_main_cleanup && {
                    let coord = cx.global::<ForegroundCoordinator>();
                    coord.active_window.is_none()
                        && coord.popout_window.is_none()
                        && !coord.opening_window
                        && !should_keep_alive_on_window_close(
                            coord.latest_state.system.minimize_to_tray_on_close,
                            coord.desktop_bridge.tray_available,
                            coord.quitting,
                        )
                });
            if should_quit {
                dispatch_app_quit_shutdown(cx);
            }
        })
        .detach();

        open_or_focus_main_window(cx, None);
    });
}

#[cfg(test)]
mod tests {
    use ratrix_core::{
        AppState, AuthState, CoreCommand, LayoutMode, RoomItem, RoomKind, SessionMeta,
    };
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
        let b_drawer_open =
            compute_loading_toast_bottom_offset(true, false, LayoutMode::LayoutB, true);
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
            participant_mixer_popover_open: true,
            preview_context_menu_open: true,
            remote_stream_context_menu_open: true,
            member_moderation_confirm_open: true,
            member_action_popover_open: true,
            pinned_popover_open: true,
            user_profile_open: true,
            account_device_revoke_confirm_open: true,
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
            SidebarRoomContextMenuState::open(
                "   ".to_owned(),
                "bad".to_owned(),
                false,
                10.0,
                20.0
            ),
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

        let err =
            "This recovery key does not match your account's current cross-signing master key.";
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
            resolve_desired_ringtone(Some(&inc_dm), false, false, 0),
            Some(RingtoneKind::Incoming)
        );
        let mut inc_silenced = inc_dm.clone();
        inc_silenced.silenced = true;
        assert_eq!(
            resolve_desired_ringtone(Some(&inc_silenced), false, false, 0),
            None
        );
        assert_eq!(
            resolve_desired_ringtone(Some(&inc_dm), true, true, 0),
            Some(RingtoneKind::OutgoingRingback)
        );
        assert_eq!(resolve_desired_ringtone(Some(&inc_dm), true, true, 1), None);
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
            resolve_window_close_action, resolve_window_closed_by_id,
            should_close_popout_on_main_window_close, PopoutCloseDisposition, WindowCloseAction,
        };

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
        let fallback =
            SavedMainWindowGeometry::capture(WindowBounds::Maximized(tiny), (1440.0, 900.0));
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
            Some(&popped_key)
        ));

        // Selecting a different non-popped stream or docking back mounts the viewport normally.
        assert!(should_mount_initial_main_viewport(
            true,
            Some(&other_key),
            Some(&popped_key)
        ));
        let docked = select_initial_active_video_stream(&streams, Some(&other_key), None);
        assert_eq!(docked.as_ref(), Some(&other_key));
        assert!(should_mount_initial_main_viewport(
            true,
            docked.as_ref(),
            None
        ));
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
}
