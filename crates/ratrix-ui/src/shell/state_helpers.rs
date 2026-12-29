//! Pure UI state types, transitions, and helpers for `RatrixShell`.

use std::time::Duration;

use ratrix_core::{
    state::{CallNotificationType, IncomingCallState},
    AppState, AuthState, CoreCommand, LayoutMode,
};
use ratrix_theme::spacing;

use crate::{
    desktop_bridge::RingtoneKind, modals::settings_modal::SettingsTab, rtc_bridge::RtcViewCommand,
    views::members_panel::MemberActionPopoverState,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ActiveModal {
    Settings,
    QuickJump,
    Verification,
    PackManager,
    DualGpuSetup,
    RoomManager,
    ForwardMessage,
    DirectMessage,
    CreateSpace,
    SpaceInvite,
    SpaceSettings,
    RoomSettings,
    WhatsNew,
}

pub(super) const TYPING_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
pub(super) const TYPING_IDLE_TIMEOUT: Duration = Duration::from_secs(4);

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

/// Transient state for the bottom-left Profile Popover and its expandable Status selector submenu.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProfilePopoverState {
    pub anchor_pos: (f32, f32),
    pub status_menu_open: bool,
}

/// Toggles the bottom-left Profile Popover at `anchor_pos`; returns `true` if now open.
pub fn toggle_profile_popover_state(
    slot: &mut Option<ProfilePopoverState>,
    anchor_pos: (f32, f32),
) -> bool {
    if slot.take().is_some() {
        false
    } else {
        *slot = Some(ProfilePopoverState {
            anchor_pos,
            status_menu_open: false,
        });
        true
    }
}

/// Closes the bottom-left Profile Popover if open; returns `true` if it was open.
pub fn close_profile_popover_state(slot: &mut Option<ProfilePopoverState>) -> bool {
    slot.take().is_some()
}

/// Toggles the Status selector submenu inside an open Profile Popover; returns the new open state.
pub fn toggle_profile_status_submenu_state(slot: &mut Option<ProfilePopoverState>) -> bool {
    if let Some(pop) = slot.as_mut() {
        pop.status_menu_open = !pop.status_menu_open;
        pop.status_menu_open
    } else {
        false
    }
}

/// Applies optimistic local status selection, collapses the status submenu cleanly, and builds
/// the [`CoreCommand::SetUserStatus`] command to dispatch to `ratrix-core`.
pub fn select_profile_status_transition(
    slot: &mut Option<ProfilePopoverState>,
    state: &mut AppState,
    status: ratrix_core::SelectableUserStatus,
) -> CoreCommand {
    state.user_status = status;
    if let Some(pop) = slot.as_mut() {
        pop.status_menu_open = false;
    }
    CoreCommand::SetUserStatus(status)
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
    pub profile_popover_open: bool,
    pub participant_mixer_popover_open: bool,
    pub preview_context_menu_open: bool,
    pub remote_stream_context_menu_open: bool,
    pub member_moderation_confirm_open: bool,
    pub member_action_popover_open: bool,
    pub pinned_popover_open: bool,
    pub user_profile_open: bool,
    pub account_device_revoke_confirm_open: bool,
    pub keybind_recorder_active: bool,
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
    CloseProfilePopover,
    CloseParticipantMixerPopover,
    ClosePreviewContextMenu,
    CloseRemoteStreamContextMenu,
    CancelMemberModeration,
    CloseMemberActionPopover,
    ClosePinnedPopover,
    CloseUserProfile,
    CancelAccountDeviceRevoke,
    CancelKeybindRecording,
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
    } else if ctx.profile_popover_open {
        Some(EscapeAction::CloseProfilePopover)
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
    } else if ctx.keybind_recorder_active {
        Some(EscapeAction::CancelKeybindRecording)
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
#[allow(clippy::large_enum_variant)]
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

pub(super) fn active_modal_inline_error(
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
        Some(ActiveModal::RoomSettings) => state.room_settings_last_error.as_deref(),
        Some(ActiveModal::PackManager) => state.last_error.as_deref(),
        _ => None,
    }
}

pub(super) fn resolve_floating_error_toast(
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

pub(super) const MAX_PRIVATE_PREVIEW_ASSETS: usize = 32;
pub(super) const MAX_PRIVATE_PREVIEW_BYTES_BUDGET: usize = 16 * 1024 * 1024;
pub(super) const MAX_DROPPED_ATTACHMENT_BYTES: usize = 100 * 1024 * 1024;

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
///
/// When `dnd_active` is `true` (`SelectableUserStatus::DoNotDisturb`), incoming call ringtone
/// audio is suppressed while the in-app incoming call banner remains visible silently.
pub fn resolve_desired_ringtone(
    incoming: Option<&IncomingCallState>,
    call_active: bool,
    outgoing_ringing: bool,
    remote_peer_count: usize,
    dnd_active: bool,
) -> Option<RingtoneKind> {
    if !call_active {
        if dnd_active {
            return None;
        }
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

pub(super) fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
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
