//! Full-bleed `#000000` Call Stage, Live Telemetry HUD, and Call Control Strip (`SPEC.md` §4.4 & §5.4).

use std::{
    cell::RefCell,
    collections::{hash_map::DefaultHasher, HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::{Arc, Weak},
};

use gpui::{
    div, prelude::*, px, AnyElement, Context, CursorStyle, FontWeight, MouseButton, MouseDownEvent,
    ScrollEvent, SharedString, Window,
};
use ratrix_core::{mxid_localpart, AppState, LayoutMode, RoomItem};
use ratrix_theme::{borders, palette, semantic, spacing, typography};

use crate::{
    fullscreen_chrome::FullscreenChromeRegion,
    layouts::shared::resolve_call_room_display_name,
    rtc_bridge::{
        is_local_preview_stream_key, RtcViewCommand, UiAudioStreamKind, UiCallConnectionState,
        UiDualShareConfig, UiDualShareFocusMode, UiDualShareLayout, UiDualShareSlot,
        UiParticipantState, UiPipScale, UiRtcState, UiVoiceInputMode,
    },
    shell::RatrixShell,
    style::{
        call_connection_semantic_hue, classify_call_quality, mono_call_e2ee_badge, mono_cta_button,
        mono_ghost_button, mono_hairline_h, mono_inline_audio_badge, mono_rgb,
        mono_screenshare_audio_badge, mono_toggle_button, render_connection_health_pill,
        semantic_danger_button, semantic_danger_toggle_button, semantic_rgb,
    },
    timeline_state::derive_monogram_initials,
    views::{
        encoder_rack::{render_audio_app_filter_selector, AudioFilterEditTarget, EncoderRackTab},
        participant_mixer::{
            can_open_participant_mixer, format_remote_screenshare_audio_badge,
            format_remote_voice_override_badge, remote_participants_for_mixer,
            render_participant_stream_control_row,
        },
        stream_popout::should_show_popout_placeholder,
        stream_zoom::render_stream_zoom_hud,
    },
};

/// Bottom inset for the Call Stage Zoom HUD pill so it never overlaps the floating bottom
/// Call Control Strip while fullscreen chrome is visible.
#[inline]
pub const fn call_stage_zoom_hud_bottom_offset(
    in_fullscreen: bool,
    fs_chrome_visible: bool,
) -> f32 {
    if in_fullscreen && fs_chrome_visible {
        60.0
    } else {
        spacing::SPACE_2
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RemoteStreamContextMenuState {
    pub participant_id: String,
    pub track_id: Option<String>,
    pub display_name: String,
    pub pos: (f32, f32),
}

pub const REMOTE_STREAM_CONTEXT_MENU_WIDTH: f32 = 252.0;
const REMOTE_STREAM_CONTEXT_MENU_HEIGHT_WITH_AUDIO: f32 = 224.0;
const REMOTE_STREAM_CONTEXT_MENU_HEIGHT_NO_AUDIO: f32 = 166.0;

#[inline]
pub const fn remote_stream_context_menu_height(has_audio: bool) -> f32 {
    if has_audio {
        REMOTE_STREAM_CONTEXT_MENU_HEIGHT_WITH_AUDIO
    } else {
        REMOTE_STREAM_CONTEXT_MENU_HEIGHT_NO_AUDIO
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteStreamContextMenuOptions {
    pub show_audio_controls: bool,
    pub pop_out_label: &'static str,
    pub fullscreen_label: &'static str,
    pub can_stop_watching: bool,
}

/// Pure option descriptor for the main-stage remote screenshare context menu.
#[inline]
pub const fn resolve_remote_stream_context_menu_options(
    has_active_audio: bool,
    is_popped_out: bool,
    in_fullscreen: bool,
    has_track_id: bool,
) -> RemoteStreamContextMenuOptions {
    RemoteStreamContextMenuOptions {
        show_audio_controls: has_active_audio,
        pop_out_label: if is_popped_out {
            "Dock Back"
        } else {
            "Pop Out"
        },
        fullscreen_label: if in_fullscreen {
            "Exit Fullscreen"
        } else {
            "Enter Fullscreen"
        },
        can_stop_watching: has_track_id,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CallStageOverride {
    #[default]
    Auto,
    Expanded,
    Collapsed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallStagePresentation {
    Hidden,
    CompactAudioBar,
    ExpandedVideoStage,
}

pub fn has_active_call_video(
    rtc: &UiRtcState,
    active_video_stream: Option<&(String, String)>,
    available_video_streams: &[(String, String)],
) -> bool {
    rtc.active_screenshare.is_some()
        || active_video_stream.is_some()
        || !available_video_streams.is_empty()
        || rtc
            .participants
            .values()
            .any(UiParticipantState::is_watching_screenshare_video)
}

pub fn resolve_call_stage_presentation(
    layout: LayoutMode,
    call_active: bool,
    viewing_call_room: bool,
    has_active_video_or_screenshare: bool,
    stage_override: CallStageOverride,
) -> CallStagePresentation {
    match layout {
        LayoutMode::LayoutB => {
            if call_active {
                CallStagePresentation::ExpandedVideoStage
            } else {
                CallStagePresentation::Hidden
            }
        }
        LayoutMode::LayoutA => {
            if !call_active || !viewing_call_room {
                CallStagePresentation::Hidden
            } else {
                match stage_override {
                    CallStageOverride::Expanded => CallStagePresentation::ExpandedVideoStage,
                    CallStageOverride::Collapsed => CallStagePresentation::CompactAudioBar,
                    CallStageOverride::Auto => {
                        if has_active_video_or_screenshare {
                            CallStagePresentation::ExpandedVideoStage
                        } else {
                            CallStagePresentation::CompactAudioBar
                        }
                    }
                }
            }
        }
        LayoutMode::LayoutC => {
            if !call_active || !viewing_call_room {
                CallStagePresentation::Hidden
            } else {
                match stage_override {
                    CallStageOverride::Expanded => CallStagePresentation::ExpandedVideoStage,
                    CallStageOverride::Collapsed => CallStagePresentation::Hidden,
                    CallStageOverride::Auto => {
                        if has_active_video_or_screenshare {
                            CallStagePresentation::ExpandedVideoStage
                        } else {
                            CallStagePresentation::Hidden
                        }
                    }
                }
            }
        }
    }
}

/// Formats the Call Stage empty-peer status label, showing `"Ringing {peer}..."` for outbound
/// 1:1 DM calls while awaiting the peer.
pub fn format_stage_waiting_label(
    is_direct: bool,
    peer_label: &str,
    outgoing_ringing: bool,
) -> String {
    let trimmed = peer_label.trim();
    if outgoing_ringing && is_direct && !trimmed.is_empty() {
        format!("Ringing {trimmed}...")
    } else {
        "Waiting for peers to join or publish video".to_owned()
    }
}

pub const SCREENSHARE_AUDIO_ERROR_SCOPE: &str = "screenshare_audio";
pub const SCREENSHARE_AUDIO_DEGRADED_SCOPE: &str = "screenshare_audio_degraded";

/// Returns the inline Call Stage / bar toggle label for live mid-share system audio.
#[inline]
pub const fn share_audio_toggle_label(local_screenshare_audio_active: bool) -> &'static str {
    if local_screenshare_audio_active {
        "[SHARE AUDIO: ON]"
    } else {
        "[SHARE AUDIO: OFF]"
    }
}

/// Builds the live mid-share audio toggle command when local screenshare is active.
#[inline]
pub fn build_toggle_screenshare_audio_command(rtc: &UiRtcState) -> Option<RtcViewCommand> {
    rtc.active_screenshare.as_ref()?;
    Some(RtcViewCommand::SetScreenshareAudioEnabled {
        enabled: !rtc.local_screenshare_audio_active,
    })
}

/// Builds the live mid-stream per-app audio filter update command when local screenshare is active.
#[inline]
pub fn build_mid_stream_audio_filter_command(
    rtc: &UiRtcState,
    filter: &crate::rtc_bridge::UiScreenshareAudioFilter,
) -> Option<RtcViewCommand> {
    rtc.active_screenshare.as_ref()?;
    Some(RtcViewCommand::UpdateScreenshareAudioFilter(
        filter.sanitized(),
    ))
}

/// Compact CallStage button label summarizing the active per-app screenshare audio filter.
#[inline]
pub fn share_audio_sources_button_label(
    filter: &crate::rtc_bridge::UiScreenshareAudioFilter,
) -> String {
    format!("[APPS: {}]", filter.short_summary())
}

/// Returns `true` when `CallStage` should render the live Dual-App monochrome layout strip.
#[inline]
pub fn should_show_dual_share_live_strip(rtc: &UiRtcState) -> bool {
    rtc.active_screenshare
        .as_ref()
        .is_some_and(|s| s.config.dual_share.enabled)
}

/// Returns a warning chip label only when a Dual-App slot's capture stream disconnected/closed
/// (never for static/unchanged windows that remain `Active` or `Waiting`).
#[inline]
pub const fn dual_share_paused_slot_warning_label(
    dual: &UiDualShareConfig,
) -> Option<&'static str> {
    if !dual.enabled {
        return None;
    }
    match (
        dual.slot_a_status.is_paused(),
        dual.slot_b_status.is_paused(),
    ) {
        (true, true) => Some("[APPS A & B PAUSED]"),
        (true, false) => Some("[APP A PAUSED]"),
        (false, true) => Some("[APP B PAUSED]"),
        (false, false) => None,
    }
}

/// Builds a live non-restarting layout switch command when Dual-App screenshare is active.
pub fn build_dual_share_layout_command(
    rtc: &UiRtcState,
    layout: UiDualShareLayout,
) -> Option<RtcViewCommand> {
    if !should_show_dual_share_live_strip(rtc) {
        return None;
    }
    Some(RtcViewCommand::UpdateDualShareLayout(layout))
}

/// Builds a live non-restarting `[SWAP A<->B]` command when Dual-App screenshare is active.
pub fn build_dual_share_swap_command(rtc: &UiRtcState) -> Option<RtcViewCommand> {
    if !should_show_dual_share_live_strip(rtc) {
        return None;
    }
    Some(RtcViewCommand::SwapDualShareSlots)
}

/// Builds a live `[SOLO A]` / `[SOLO B]` toggle command (clicking active solo returns to `Composite`).
pub fn build_dual_share_solo_toggle_command(
    rtc: &UiRtcState,
    target: UiDualShareFocusMode,
) -> Option<RtcViewCommand> {
    let dual = &rtc.active_screenshare.as_ref()?.config.dual_share;
    if !dual.enabled {
        return None;
    }
    let next = if dual.focus_mode == target {
        UiDualShareFocusMode::Composite
    } else {
        target
    };
    Some(RtcViewCommand::SetDualShareSolo(next))
}

/// Builds a live `[REPLACE A]` / `[REPLACE B]` command when Dual-App screenshare is active.
pub fn build_dual_share_replace_slot_command(
    rtc: &UiRtcState,
    slot: UiDualShareSlot,
    target_id: Option<String>,
    label: Option<String>,
) -> Option<RtcViewCommand> {
    if !should_show_dual_share_live_strip(rtc) {
        return None;
    }
    Some(RtcViewCommand::ReplaceDualShareSlot {
        slot,
        target_id,
        label,
    })
}

/// Returns `true` when the local screenshare preview/header should display `[AUDIO]`.
#[inline]
pub const fn should_show_local_screenshare_audio_badge(rtc: &UiRtcState) -> bool {
    rtc.active_screenshare.is_some() && rtc.local_screenshare_audio_active
}

/// Returns `true` when a remote participant's screenshare tile/row should display `[AUDIO]`.
#[inline]
pub const fn should_show_remote_screenshare_audio_badge(participant: &UiParticipantState) -> bool {
    participant.has_screenshare_video
        && participant.screenshare_video_subscribed
        && participant.has_screenshare_audio
        && participant.screenshare_audio_subscribed
}

/// Returns `true` when the Call Stage header should render remote stream metadata/controls
/// (`STREAM: ...`, `[AUDIO]`, `[VOL]`). When remote video is displayed with the interactive
/// canvas overlay present, those controls live exclusively on the canvas overlay to prevent
/// duplication across normal, narrow, and fullscreen views.
#[inline]
pub const fn should_show_header_remote_stream_controls(
    has_video: bool,
    is_local_preview: bool,
    has_canvas_overlay: bool,
) -> bool {
    !has_video || is_local_preview || !has_canvas_overlay
}

/// Returns `true` when the Call Stage header should display `[AUDIO]` for the focused stream.
pub fn should_show_stage_header_audio_badge(
    rtc: &UiRtcState,
    active_video_stream: Option<&(String, String)>,
) -> bool {
    match active_video_stream {
        Some(key) if is_local_preview_stream_key(key) => {
            should_show_local_screenshare_audio_badge(rtc)
        }
        Some(key) => rtc
            .participants
            .get(&key.0)
            .is_some_and(should_show_remote_screenshare_audio_badge),
        None => should_show_local_screenshare_audio_badge(rtc),
    }
}

/// Formats a multi-stream selector chip label with `[AUDIO]` when stream audio is active.
pub fn format_stream_selector_label(
    key: &(String, String),
    idx: usize,
    rtc: &UiRtcState,
) -> String {
    if is_local_preview_stream_key(key) {
        if should_show_local_screenshare_audio_badge(rtc) {
            "Local Preview [AUDIO]".to_owned()
        } else {
            "Local Preview".to_owned()
        }
    } else if let Some(p) = rtc.participants.get(&key.0) {
        if let Some(badge) = format_remote_screenshare_audio_badge(
            should_show_remote_screenshare_audio_badge(p),
            p.screenshare_audio_gain(),
            p.screenshare_audio_locally_muted(),
        ) {
            format!("Stream: {} {badge}", p.display_name)
        } else {
            format!("Stream: {}", p.display_name)
        }
    } else {
        format!("Stream {}", idx + 1)
    }
}

/// Suppresses the generic `RTC Error` strip when the same message is already shown by
/// [`ScreenshareAudioWarningState`].
#[inline]
pub fn should_show_generic_rtc_error<'a>(
    last_error: Option<&'a str>,
    audio_warning: Option<&str>,
) -> Option<&'a str> {
    match (last_error, audio_warning) {
        (Some(err), Some(warn)) if err == warn => None,
        _ => last_error,
    }
}

/// Non-fatal inline warning state for `RtcViewEvent::ErrorOccurred` on
/// `"screenshare_audio"` (failed-to-start / video-only fallback) and
/// `"screenshare_audio_degraded"` (active degraded loopback such as Windows `< 20348`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScreenshareAudioWarningState {
    message: Option<String>,
    active_degraded: bool,
}

impl ScreenshareAudioWarningState {
    #[inline]
    pub fn active_message(&self) -> Option<&str> {
        self.message.as_deref()
    }

    #[inline]
    pub fn is_active_degraded(&self) -> bool {
        self.message.is_some() && self.active_degraded
    }

    pub fn on_rtc_error(&mut self, scope: &str, message: &str) -> bool {
        let active_degraded = match scope {
            SCREENSHARE_AUDIO_ERROR_SCOPE => false,
            SCREENSHARE_AUDIO_DEGRADED_SCOPE => true,
            _ => return false,
        };
        let trimmed = message.trim();
        let next = if trimmed.is_empty() {
            if active_degraded {
                "System audio loopback is running in degraded mode; call voices may echo."
                    .to_owned()
            } else {
                "System audio capture is unavailable; continuing video-only screenshare.".to_owned()
            }
        } else {
            trimmed.to_owned()
        };
        if self.message.as_deref() == Some(next.as_str()) && self.active_degraded == active_degraded
        {
            return false;
        }
        self.message = Some(next);
        self.active_degraded = active_degraded;
        true
    }

    pub fn dismiss(&mut self) -> bool {
        self.active_degraded = false;
        self.message.take().is_some()
    }

    pub fn sync_with_rtc_state(&mut self, rtc: &UiRtcState) -> bool {
        if self.message.is_none() {
            return false;
        }
        let should_clear = if self.active_degraded {
            !rtc.connection.is_active()
                || rtc.active_screenshare.is_none()
                || !rtc.local_screenshare_audio_active
        } else {
            !rtc.connection.is_active()
                || rtc.active_screenshare.is_none()
                || rtc.local_screenshare_audio_active
        };
        if should_clear {
            self.message = None;
            self.active_degraded = false;
            return true;
        }
        false
    }
}

/// UI watch-state action derived for a remote participant's screenshare video publication.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteVideoWatchAction {
    None,
    Watching { track_id: String },
    Stopped { track_id: String },
}

/// Derives whether a remote participant should display `[STOP WATCHING]`, `[WATCH STREAM]`, or
/// no watch control based on their published video track SID and subscription state.
pub fn resolve_remote_video_watch_action(
    video_track_id: Option<&str>,
    is_watching: bool,
) -> RemoteVideoWatchAction {
    let Some(track_id) = video_track_id.filter(|id| !id.trim().is_empty()) else {
        return RemoteVideoWatchAction::None;
    };
    if is_watching {
        RemoteVideoWatchAction::Watching {
            track_id: track_id.to_owned(),
        }
    } else {
        RemoteVideoWatchAction::Stopped {
            track_id: track_id.to_owned(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallParticipantBadge {
    pub key: String,
    pub user_id: Option<String>,
    pub display_name: String,
    pub initials: String,
    pub avatar_url: Option<String>,
    pub is_local: bool,
    pub is_sfu_connected: bool,
    pub is_speaking: bool,
    pub is_muted: bool,
    pub is_deafened: bool,
    pub is_server_muted: bool,
    pub mic_muted_remotely: bool,
    pub voice_locally_muted: bool,
    pub voice_override_badge: Option<String>,
    pub is_sharing_screen: bool,
    pub video_track_id: Option<String>,
    pub is_watching_screen: bool,
    pub has_screenshare_audio: bool,
    pub screenshare_audio_locally_muted: bool,
    pub screenshare_audio_badge: Option<String>,
    pub testing_mic: bool,
}

/// Default maximum number of nested participant rows rendered directly under a sidebar channel
/// before collapsing the remainder into a `+N more` pill.
pub const SIDEBAR_CALL_PARTICIPANT_CAP: usize = 8;

/// Splits a call participant slice into the visible sidebar rows and the overflow count (`+N more`).
#[inline]
pub fn cap_sidebar_call_participants(
    participants: &[CallParticipantBadge],
    max_visible: usize,
) -> (&[CallParticipantBadge], usize) {
    if max_visible == 0 || participants.len() <= max_visible {
        (participants, 0)
    } else {
        (
            &participants[..max_visible],
            participants.len() - max_visible,
        )
    }
}

#[inline]
fn is_user_server_muted_in_room(state: &AppState, room_id: &str, user_id: &str) -> bool {
    let uid = user_id.trim();
    if uid.is_empty() {
        return false;
    }
    state.room_members_for(room_id).is_some_and(|snap| {
        snap.members
            .iter()
            .find(|m| m.user_id == uid)
            .is_some_and(|m| snap.is_member_muted(m))
    })
}

fn resolve_call_participant_display_name(
    state: &AppState,
    room_id: &str,
    user_id: &str,
    hint: Option<&str>,
) -> String {
    if let Some(name) = hint
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != user_id)
    {
        return name.to_owned();
    }
    if let Some(name) = state.known_display_name_for_sender(room_id, user_id) {
        let trimmed = name.trim();
        if !trimmed.is_empty() && trimmed != user_id {
            return trimmed.to_owned();
        }
    }
    let localpart = mxid_localpart(user_id).trim();
    if !localpart.is_empty() {
        localpart.to_owned()
    } else {
        user_id.to_owned()
    }
}

pub fn collect_call_participants(
    room_id: &str,
    rtc: &UiRtcState,
    local_user_id: Option<&str>,
    local_display_name: &str,
    local_speaking: bool,
) -> Vec<CallParticipantBadge> {
    if !rtc.connection.is_active() || rtc.active_room_id.as_deref() != Some(room_id) {
        return Vec::new();
    }

    let local_name = {
        let trimmed = local_display_name.trim();
        if trimmed.is_empty() {
            "You".to_owned()
        } else {
            trimmed.to_owned()
        }
    };
    let local_key = rtc
        .local_participant_id
        .clone()
        .or_else(|| local_user_id.map(str::to_owned))
        .unwrap_or_else(|| "__local__".to_owned());

    let mut out = Vec::with_capacity(rtc.participants.len() + 1);
    let mut seen_ids = HashSet::new();
    seen_ids.insert(local_key.clone());

    out.push(CallParticipantBadge {
        key: local_key,
        user_id: local_user_id.map(str::to_owned),
        initials: derive_monogram_initials(&local_name),
        display_name: local_name,
        avatar_url: None,
        is_local: true,
        is_sfu_connected: true,
        is_speaking: local_speaking && !rtc.mic_muted && !rtc.local_testing_mic,
        is_muted: rtc.mic_muted || rtc.deafened,
        is_deafened: rtc.deafened,
        is_server_muted: rtc.mic_force_muted_by_room,
        mic_muted_remotely: rtc.mic_muted,
        voice_locally_muted: false,
        voice_override_badge: None,
        is_sharing_screen: rtc.active_screenshare.is_some(),
        video_track_id: None,
        is_watching_screen: false,
        has_screenshare_audio: should_show_local_screenshare_audio_badge(rtc),
        screenshare_audio_locally_muted: false,
        screenshare_audio_badge: None,
        testing_mic: rtc.local_testing_mic,
    });

    for p in rtc.participants.values() {
        if rtc.local_participant_id.as_deref() == Some(p.participant_id.as_str()) {
            continue;
        }
        if let Some(uid) = local_user_id {
            if !p.user_id.is_empty() && p.user_id == uid {
                continue;
            }
        }
        if !seen_ids.insert(p.participant_id.clone()) {
            continue;
        }

        let name = {
            let trimmed = p.display_name.trim();
            if trimmed.is_empty() {
                p.user_id.clone()
            } else {
                trimmed.to_owned()
            }
        };
        let has_screen_audio = should_show_remote_screenshare_audio_badge(p);
        out.push(CallParticipantBadge {
            key: p.participant_id.clone(),
            user_id: (!p.user_id.trim().is_empty()).then(|| p.user_id.clone()),
            initials: derive_monogram_initials(&name),
            display_name: name,
            avatar_url: None,
            is_local: false,
            is_sfu_connected: true,
            is_speaking: p.is_speaking && !p.testing_mic,
            is_muted: p.mic_muted_remotely || p.audio.voice_muted,
            is_deafened: false,
            is_server_muted: false,
            mic_muted_remotely: p.mic_muted_remotely,
            voice_locally_muted: p.voice_locally_muted(),
            voice_override_badge: format_remote_voice_override_badge(
                p.voice_gain(),
                p.voice_locally_muted(),
            ),
            is_sharing_screen: p.has_screenshare_video,
            video_track_id: p.published_video_track_id().map(str::to_owned),
            is_watching_screen: p.is_watching_screenshare_video(),
            has_screenshare_audio: has_screen_audio,
            screenshare_audio_locally_muted: p.screenshare_audio_locally_muted(),
            screenshare_audio_badge: format_remote_screenshare_audio_badge(
                has_screen_audio,
                p.screenshare_audio_gain(),
                p.screenshare_audio_locally_muted(),
            ),
            testing_mic: p.testing_mic,
        });
    }

    out
}

/// Returns `true` when a signaling-only `ActiveCallMember` should be suppressed because
/// LiveKit already emitted `ParticipantDisconnected` for that user in our currently
/// connected room at `disconnected_at_ms >= member.created_ts_ms` (`origin_server_ts`).
#[inline]
pub fn is_signaling_member_suppressed_by_sfu_departure(
    room_id: &str,
    member: &ratrix_core::state::ActiveCallMember,
    rtc: &UiRtcState,
) -> bool {
    if !matches!(rtc.connection, UiCallConnectionState::Connected)
        || rtc.active_room_id.as_deref() != Some(room_id)
    {
        return false;
    }
    rtc.remote_departed_at_ms
        .get(&member.user_id)
        .is_some_and(|&disconnected_at_ms| member.created_ts_ms <= disconnected_at_ms)
}

/// Unified call participant projection for any room (voice, text, or DM) across Layouts A, B, and C.
///
/// - When the local user is **not** connected to `room_id`'s call: projects deduplicated,
///   non-expired MatrixRTC `active_call_members` (`is_sfu_connected = false`, one row per user).
/// - When the local user **is** connected to `room_id`'s call: starts from live `ratrix-rtc` SFU
///   participant state (`is_sfu_connected = true` with speaking, mute/deaf, and `LIVE` badges)
///   enriched with cached avatars/display names, and merges any MatrixRTC signaling peers not yet
///   present in the SFU without creating duplicate rows (suppressing stale signaling-only entries
///   whose `origin_server_ts <= disconnected_at_ms` after LiveKit `ParticipantDisconnected`).
pub fn collect_room_call_participants(
    room_id: &str,
    state: &AppState,
    rtc: &UiRtcState,
    local_speaking: bool,
    now_ms: u64,
) -> Vec<CallParticipantBadge> {
    if room_id.trim().is_empty() {
        return Vec::new();
    }
    let own_user_id = state.auth.user_id();
    let signaling_users = if let Some(raw_members) = state.active_call_members.get(room_id) {
        let filtered: Vec<ratrix_core::state::ActiveCallMember> = raw_members
            .iter()
            .filter(|m| {
                m.is_live_at(now_ms)
                    && !is_signaling_member_suppressed_by_sfu_departure(room_id, m, rtc)
            })
            .cloned()
            .collect();
        ratrix_core::state::deduplicate_active_call_users_unfiltered(&filtered)
    } else {
        Vec::new()
    };
    let in_this_room_call =
        rtc.connection.is_active() && rtc.active_room_id.as_deref() == Some(room_id);

    if in_this_room_call {
        let local_display_name = own_user_id
            .map(|uid| resolve_call_participant_display_name(state, room_id, uid, None))
            .unwrap_or_else(|| "You".to_owned());
        let mut out = collect_call_participants(
            room_id,
            rtc,
            own_user_id,
            &local_display_name,
            local_speaking,
        );
        let mut seen_users: HashSet<String> = HashSet::new();
        for badge in &mut out {
            if let Some(ref uid) = badge.user_id {
                seen_users.insert(uid.clone());
                let resolved_name = resolve_call_participant_display_name(
                    state,
                    room_id,
                    uid,
                    Some(&badge.display_name),
                );
                if resolved_name != badge.display_name {
                    badge.display_name = resolved_name;
                    badge.initials = derive_monogram_initials(&badge.display_name);
                }
                badge.avatar_url = state
                    .known_avatar_url_for_user(room_id, uid)
                    .map(str::to_owned);
                if !badge.is_local {
                    badge.is_server_muted = is_user_server_muted_in_room(state, room_id, uid);
                }
            }
        }
        if let Some(uid) = own_user_id {
            seen_users.insert(uid.to_owned());
        }

        for member in signaling_users {
            if !seen_users.insert(member.user_id.clone()) {
                continue;
            }
            let display_name = resolve_call_participant_display_name(
                state,
                room_id,
                &member.user_id,
                member.display_name.as_deref(),
            );
            let avatar_url = member
                .avatar_url
                .clone()
                .filter(|u| u.trim().starts_with("mxc://"))
                .or_else(|| {
                    state
                        .known_avatar_url_for_user(room_id, &member.user_id)
                        .map(str::to_owned)
                });
            let is_local = own_user_id == Some(member.user_id.as_str());
            let is_server_muted = if is_local {
                rtc.mic_force_muted_by_room
            } else {
                is_user_server_muted_in_room(state, room_id, &member.user_id)
            };
            out.push(CallParticipantBadge {
                key: format!("sig-{}", member.user_id),
                user_id: Some(member.user_id),
                initials: derive_monogram_initials(&display_name),
                display_name,
                avatar_url,
                is_local,
                is_sfu_connected: false,
                is_speaking: false,
                is_muted: false,
                is_deafened: false,
                is_server_muted,
                mic_muted_remotely: false,
                voice_locally_muted: false,
                voice_override_badge: None,
                is_sharing_screen: false,
                video_track_id: None,
                is_watching_screen: false,
                has_screenshare_audio: false,
                screenshare_audio_locally_muted: false,
                screenshare_audio_badge: None,
                testing_mic: false,
            });
        }
        return out;
    }

    signaling_users
        .into_iter()
        .map(|member| {
            let display_name = resolve_call_participant_display_name(
                state,
                room_id,
                &member.user_id,
                member.display_name.as_deref(),
            );
            let avatar_url = member
                .avatar_url
                .filter(|u| u.trim().starts_with("mxc://"))
                .or_else(|| {
                    state
                        .known_avatar_url_for_user(room_id, &member.user_id)
                        .map(str::to_owned)
                });
            let is_local = own_user_id == Some(member.user_id.as_str());
            let is_server_muted = is_user_server_muted_in_room(state, room_id, &member.user_id);
            CallParticipantBadge {
                key: format!("sig-{}", member.user_id),
                user_id: Some(member.user_id),
                initials: derive_monogram_initials(&display_name),
                display_name,
                avatar_url,
                is_local,
                is_sfu_connected: false,
                is_speaking: false,
                is_muted: false,
                is_deafened: false,
                is_server_muted,
                mic_muted_remotely: false,
                voice_locally_muted: false,
                voice_override_badge: None,
                is_sharing_screen: false,
                video_track_id: None,
                is_watching_screen: false,
                has_screenshare_audio: false,
                screenshare_audio_locally_muted: false,
                screenshare_audio_badge: None,
                testing_mic: false,
            }
        })
        .collect()
}

/// Maximum number of per-room call participant slices retained in [`RoomCallParticipantsCache`].
const ROOM_CALL_PARTICIPANTS_CACHE_MAX_ROOMS: usize = 256;

/// Computes a deterministic, zero-allocation fingerprint over all state/RTC fields that can
/// change `collect_room_call_participants` for any room.
fn compute_call_participants_fingerprint(
    state: &AppState,
    rtc: &UiRtcState,
    local_speaking: bool,
    now_ms: u64,
) -> u64 {
    let mut h = DefaultHasher::new();
    state.auth.user_id().hash(&mut h);
    local_speaking.hash(&mut h);
    std::mem::discriminant(&rtc.connection).hash(&mut h);
    rtc.active_room_id.hash(&mut h);
    rtc.mic_muted.hash(&mut h);
    rtc.mic_force_muted_by_room.hash(&mut h);
    rtc.deafened.hash(&mut h);
    rtc.active_screenshare.is_some().hash(&mut h);
    rtc.local_screenshare_audio_active.hash(&mut h);
    rtc.participants.len().hash(&mut h);
    for (key, p) in &rtc.participants {
        key.hash(&mut h);
        p.participant_id.hash(&mut h);
        p.user_id.hash(&mut h);
        p.display_name.hash(&mut h);
        p.is_speaking.hash(&mut h);
        p.mic_muted_remotely.hash(&mut h);
        p.voice_locally_muted().hash(&mut h);
        p.voice_gain().to_bits().hash(&mut h);
        p.has_screenshare_video.hash(&mut h);
        p.screenshare_video_track_ids.hash(&mut h);
        p.screenshare_video_subscribed.hash(&mut h);
        p.has_screenshare_audio.hash(&mut h);
        p.screenshare_audio_subscribed.hash(&mut h);
        p.screenshare_audio_locally_muted().hash(&mut h);
        p.screenshare_audio_gain().to_bits().hash(&mut h);
        p.testing_mic.hash(&mut h);
        if let Some(ref active_rid) = rtc.active_room_id {
            state
                .known_display_name_for_sender(active_rid, &p.participant_id)
                .hash(&mut h);
            state
                .known_avatar_url_for_user(active_rid, &p.participant_id)
                .hash(&mut h);
            is_user_server_muted_in_room(state, active_rid, &p.user_id).hash(&mut h);
        }
    }
    rtc.remote_departed_at_ms.len().hash(&mut h);
    for (uid, ts) in &rtc.remote_departed_at_ms {
        uid.hash(&mut h);
        ts.hash(&mut h);
    }
    state.active_call_members.len().hash(&mut h);
    for (rid, members) in &state.active_call_members {
        rid.hash(&mut h);
        for m in members {
            if m.is_live_at(now_ms) && !is_signaling_member_suppressed_by_sfu_departure(rid, m, rtc)
            {
                m.user_id.hash(&mut h);
                m.created_ts_ms.hash(&mut h);
                m.display_name.hash(&mut h);
                m.avatar_url.hash(&mut h);
                state
                    .known_display_name_for_sender(rid, &m.user_id)
                    .hash(&mut h);
                state
                    .known_avatar_url_for_user(rid, &m.user_id)
                    .hash(&mut h);
                is_user_server_muted_in_room(state, rid, &m.user_id).hash(&mut h);
            }
        }
    }
    h.finish()
}

/// Revision-keyed memoization cache for per-room `collect_room_call_participants` projections.
///
/// Rooms with no active signaling members and not hosting the active RTC call return an empty
/// shared slice with zero allocations and zero map insertions.
pub struct RoomCallParticipantsCache {
    revision: u64,
    hits: u64,
    misses: u64,
    last_fingerprint: Option<u64>,
    last_state_weak: Weak<AppState>,
    last_rtc_weak: Weak<UiRtcState>,
    last_local_speaking: bool,
    last_expiry_bucket: u64,
    empty: Arc<[CallParticipantBadge]>,
    by_room: HashMap<String, Arc<[CallParticipantBadge]>>,
}

impl Default for RoomCallParticipantsCache {
    fn default() -> Self {
        Self::new()
    }
}

impl RoomCallParticipantsCache {
    pub fn new() -> Self {
        Self {
            revision: 0,
            hits: 0,
            misses: 0,
            last_fingerprint: None,
            last_state_weak: Weak::new(),
            last_rtc_weak: Weak::new(),
            last_local_speaking: false,
            last_expiry_bucket: 0,
            empty: Arc::from([]),
            by_room: HashMap::new(),
        }
    }

    /// Monotonic revision incremented only when call participant inputs actually change.
    #[inline]
    pub const fn revision(&self) -> u64 {
        self.revision
    }

    #[inline]
    pub const fn hits(&self) -> u64 {
        self.hits
    }

    #[inline]
    pub const fn misses(&self) -> u64 {
        self.misses
    }

    pub fn clear(&mut self) {
        self.last_fingerprint = None;
        self.last_state_weak = Weak::new();
        self.last_rtc_weak = Weak::new();
        self.last_local_speaking = false;
        self.last_expiry_bucket = 0;
        self.by_room.clear();
    }

    fn sync_revision_for_arc(
        &mut self,
        state: &Arc<AppState>,
        rtc: &Arc<UiRtcState>,
        local_speaking: bool,
        now_ms: u64,
    ) {
        let expiry_bucket = if state.active_call_members.is_empty() {
            0
        } else {
            now_ms / 1_000
        };
        if self.last_fingerprint.is_some()
            && self.last_local_speaking == local_speaking
            && self.last_expiry_bucket == expiry_bucket
            && self.last_state_weak.strong_count() > 0
            && self.last_rtc_weak.strong_count() > 0
            && std::ptr::eq(self.last_state_weak.as_ptr(), Arc::as_ptr(state))
            && std::ptr::eq(self.last_rtc_weak.as_ptr(), Arc::as_ptr(rtc))
        {
            return;
        }
        self.sync_revision(state, rtc, local_speaking, now_ms);
        self.last_state_weak = Arc::downgrade(state);
        self.last_rtc_weak = Arc::downgrade(rtc);
        self.last_local_speaking = local_speaking;
        self.last_expiry_bucket = expiry_bucket;
    }

    fn sync_revision(
        &mut self,
        state: &AppState,
        rtc: &UiRtcState,
        local_speaking: bool,
        now_ms: u64,
    ) {
        let fp = compute_call_participants_fingerprint(state, rtc, local_speaking, now_ms);
        if self.last_fingerprint != Some(fp) {
            self.last_fingerprint = Some(fp);
            self.revision = self.revision.wrapping_add(1);
            self.by_room.clear();
        }
    }

    /// Returns memoized participants for `room_id` using the O(1) `Weak` pointer fast path.
    pub fn get_or_compute_for_arc(
        &mut self,
        room_id: &str,
        state: &Arc<AppState>,
        rtc: &Arc<UiRtcState>,
        local_speaking: bool,
        now_ms: u64,
    ) -> Arc<[CallParticipantBadge]> {
        self.sync_revision_for_arc(state, rtc, local_speaking, now_ms);
        self.lookup_or_populate(room_id, state, rtc, local_speaking, now_ms)
    }

    /// Returns memoized participants for `room_id`, invalidating immediately when signaling,
    /// RTC participants, speaking state, or profile metadata change.
    pub fn get_or_compute(
        &mut self,
        room_id: &str,
        state: &AppState,
        rtc: &UiRtcState,
        local_speaking: bool,
        now_ms: u64,
    ) -> Arc<[CallParticipantBadge]> {
        self.sync_revision(state, rtc, local_speaking, now_ms);
        self.lookup_or_populate(room_id, state, rtc, local_speaking, now_ms)
    }

    fn lookup_or_populate(
        &mut self,
        room_id: &str,
        state: &AppState,
        rtc: &UiRtcState,
        local_speaking: bool,
        now_ms: u64,
    ) -> Arc<[CallParticipantBadge]> {
        if room_id.trim().is_empty() {
            self.hits += 1;
            return Arc::clone(&self.empty);
        }
        let in_this_room_call =
            rtc.connection.is_active() && rtc.active_room_id.as_deref() == Some(room_id);
        let has_signaling_entry = state
            .active_call_members
            .get(room_id)
            .is_some_and(|list| !list.is_empty());
        if !in_this_room_call && !has_signaling_entry {
            self.hits += 1;
            return Arc::clone(&self.empty);
        }
        if let Some(cached) = self.by_room.get(room_id) {
            self.hits += 1;
            return Arc::clone(cached);
        }
        self.misses += 1;
        let computed: Arc<[CallParticipantBadge]> =
            collect_room_call_participants(room_id, state, rtc, local_speaking, now_ms).into();
        if self.by_room.len() >= ROOM_CALL_PARTICIPANTS_CACHE_MAX_ROOMS {
            self.by_room.clear();
        }
        self.by_room
            .insert(room_id.to_owned(), Arc::clone(&computed));
        computed
    }
}

thread_local! {
    static ROOM_CALL_PARTICIPANTS_CACHE: RefCell<RoomCallParticipantsCache> =
        RefCell::new(RoomCallParticipantsCache::new());
}

/// Returns memoized call participants for `room_id` on the GPUI foreground thread.
pub(crate) fn cached_room_call_participants(
    room_id: &str,
    state: &Arc<AppState>,
    rtc: &Arc<UiRtcState>,
    local_speaking: bool,
    now_ms: u64,
) -> Arc<[CallParticipantBadge]> {
    ROOM_CALL_PARTICIPANTS_CACHE.with(|cache| {
        cache
            .borrow_mut()
            .get_or_compute_for_arc(room_id, state, rtc, local_speaking, now_ms)
    })
}

/// Releases any retained `Weak` state references and cached participant slices on logout/teardown.
pub(crate) fn clear_room_call_participants_cache() {
    ROOM_CALL_PARTICIPANTS_CACHE.with(|cache| {
        cache.borrow_mut().clear();
    });
}

/// Computes the effective live participant count for `room_id`, merging MatrixRTC signaling and
/// the local user's active LiveKit SFU session without double-counting.
pub fn effective_room_call_count(
    room_id: &str,
    state: &AppState,
    rtc: &UiRtcState,
    now_ms: u64,
) -> usize {
    let merged = collect_room_call_participants(room_id, state, rtc, false, now_ms);
    if matches!(rtc.connection, UiCallConnectionState::Connected)
        && rtc.active_room_id.as_deref() == Some(room_id)
    {
        return merged.len().max(1);
    }
    if !merged.is_empty() {
        return merged.len();
    }
    state.active_call_member_count_at(room_id, now_ms)
}

/// Projection for the compact non-intrusive active-call banner at the top of the chat pane
/// when viewing a room with an ongoing call that the local user has not joined yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatPaneActiveCallBanner {
    pub room_id: String,
    pub participants: Vec<CallParticipantBadge>,
    pub participant_count: usize,
    pub summary_text: String,
    pub can_join: bool,
    pub in_another_call: bool,
}

/// Formats a concise participant summary such as `"Alice, Bob in voice call (2)"` or
/// `"Alice, Bob, Carol +2 more in voice call (5)"`.
pub fn format_active_call_participants_summary(
    participants: &[CallParticipantBadge],
    total_count: usize,
) -> String {
    let count = total_count.max(participants.len());
    if participants.is_empty() {
        return if count == 1 {
            "1 person in voice call".to_owned()
        } else {
            format!("{count} people in voice call")
        };
    }
    const MAX_NAMES: usize = 3;
    let shown: Vec<&str> = participants
        .iter()
        .take(MAX_NAMES)
        .map(|p| p.display_name.as_str())
        .collect();
    let remaining = count.saturating_sub(shown.len());
    if remaining > 0 {
        format!(
            "{} +{remaining} more in voice call ({count})",
            shown.join(", ")
        )
    } else {
        format!("{} in voice call ({count})", shown.join(", "))
    }
}

/// Returns `true` when the local user is permitted by room power levels to join a call in `room_id`.
pub fn can_local_join_call_in_room(state: &AppState, rtc: &UiRtcState, room_id: &str) -> bool {
    let trimmed = room_id.trim();
    if trimmed.is_empty() {
        return false;
    }
    if rtc.call_join_blocked_rooms.contains(trimmed) {
        return false;
    }
    if let Some(snap) = state.room_members_for(trimmed) {
        if !snap.can_local_join_call() {
            return false;
        }
    }
    true
}

/// Resolves whether the chat pane should display an active-call banner for `room`.
///
/// Shown whenever `room` is a joined room with `>= 1` active call participants and the local
/// user is **not** currently connected to that room's call.
pub fn resolve_chat_pane_active_call_banner(
    room: Option<&RoomItem>,
    state: &AppState,
    rtc: &UiRtcState,
    now_ms: u64,
) -> Option<ChatPaneActiveCallBanner> {
    let room = room?;
    if room.is_invited || room.id.trim().is_empty() {
        return None;
    }
    let in_this_room_call =
        rtc.connection.is_active() && rtc.active_room_id.as_deref() == Some(room.id.as_str());
    if in_this_room_call {
        return None;
    }
    let participants = collect_room_call_participants(&room.id, state, rtc, false, now_ms);
    let participant_count = participants
        .len()
        .max(state.active_call_member_count_at(&room.id, now_ms));
    if participant_count == 0 {
        return None;
    }
    let summary_text = format_active_call_participants_summary(&participants, participant_count);
    let in_another_call = rtc.connection.is_active();
    let can_join = !in_another_call && can_local_join_call_in_room(state, rtc, &room.id);
    Some(ChatPaneActiveCallBanner {
        room_id: room.id.clone(),
        participants,
        participant_count,
        summary_text,
        can_join,
        in_another_call,
    })
}

/// Renders a slim horizontal monochrome participant strip for audio-only calls in Layout A.
pub fn render_compact_audio_call_bar(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let rtc = shell.rtc_state();
    let app_state = shell.state();
    let active_room_id = app_state.active_room_id.as_str();
    let own_mxid = app_state.auth.user_id();
    let local_display_name = own_mxid
        .and_then(|uid| {
            app_state
                .known_display_name_for_sender(active_room_id, uid)
                .or_else(|| Some(mxid_localpart(uid).to_owned()))
        })
        .unwrap_or_else(|| "You".to_owned());
    let mut participants = collect_call_participants(
        active_room_id,
        rtc,
        own_mxid,
        &local_display_name,
        shell.mic_meter().gate_open,
    );
    for p in &mut participants {
        if !p.is_local {
            if let Some(ref uid) = p.user_id {
                p.is_server_muted = is_user_server_muted_in_room(app_state, active_room_id, uid);
            }
        }
    }
    let (status_label, status_color) = match rtc.connection {
        UiCallConnectionState::Connected => ("● LIVE", semantic_rgb(semantic::OK_FG)),
        UiCallConnectionState::Reconnecting => ("● RECONN", semantic_rgb(semantic::WARN_FG)),
        UiCallConnectionState::Failed(_) => ("● FAILED", semantic_rgb(semantic::DANGER_FG)),
        _ => ("● JOINING", semantic_rgb(semantic::WARN_FG)),
    };
    let rtt_chip = rtc.telemetry.rtt_ms.map(|ms| {
        let color = classify_call_quality(Some(ms), rtc.telemetry.packet_loss_pct)
            .semantic_hue()
            .map(|hue| semantic_rgb(semantic::tone(hue).fg))
            .unwrap_or_else(|| mono_rgb(palette::TEXT_SECONDARY));
        (format!("{ms}ms"), color)
    });

    let participant_chips: Vec<AnyElement> = participants
        .into_iter()
        .map(|p| {
            let dot = if p.is_speaking { "●" } else { "○" };
            let border_color = if p.is_speaking {
                palette::BORDER_BRIGHT
            } else {
                palette::BORDER_SUBTLE
            };
            let bg_color = if p.is_speaking {
                palette::BG_HOVER
            } else {
                palette::BG_ELEVATED
            };
            let text_color = if p.is_speaking {
                palette::PURE_WHITE
            } else {
                palette::TEXT_PRIMARY
            };
            let mixer_open = !p.is_local && shell.is_participant_volume_mixer_open_for(&p.key);
            let pid_ctx = p.key.clone();
            let pid_audio = p.key.clone();
            let pid_vol = p.key.clone();
            let show_remote_muted = if p.is_local {
                p.is_muted
            } else {
                p.mic_muted_remotely
            };
            div()
                .id(SharedString::from(format!("compact-bar-peer-{}", p.key)))
                .px(px(spacing::SPACE_2))
                .py(px(2.0))
                .bg(mono_rgb(bg_color))
                .border_1()
                .border_color(mono_rgb(border_color))
                .when(!p.is_local, |chip| {
                    chip.on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_participant_volume_mixer(
                                pid_ctx.clone(),
                                f32::from(ev.position.x),
                                f32::from(ev.position.y),
                                cx,
                            );
                        }),
                    )
                })
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .max_w(px(260.0))
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_2XS))
                        .text_color(mono_rgb(text_color))
                        .child(dot),
                )
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .when(p.is_speaking, |el| el.font_weight(FontWeight::BOLD))
                        .text_color(mono_rgb(text_color))
                        .child(SharedString::from(p.display_name)),
                )
                .when(p.testing_mic, |chip| {
                    chip.child(
                        div()
                            .flex_shrink_0()
                            .px(px(3.0))
                            .bg(mono_rgb(palette::BG_BASE))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("TESTING MIC"),
                    )
                })
                .when(p.is_server_muted, |chip| {
                    chip.child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(3.0))
                            .bg(semantic_rgb(semantic::DANGER_BG))
                            .border_1()
                            .border_color(semantic_rgb(semantic::DANGER_BORDER))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(semantic_rgb(semantic::DANGER_FG))
                            .child("MOD MUTED"),
                    )
                })
                .when(!p.is_server_muted && show_remote_muted, |chip| {
                    chip.child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(if p.is_local {
                                FontWeight::BOLD
                            } else {
                                FontWeight::NORMAL
                            })
                            .text_color(if p.is_local {
                                semantic_rgb(semantic::DANGER_FG)
                            } else {
                                mono_rgb(palette::TEXT_MUTED)
                            })
                            .child("MUTED"),
                    )
                })
                .when_some(
                    (!p.is_local)
                        .then_some(p.voice_override_badge.clone())
                        .flatten(),
                    |chip, label| {
                        chip.child(mono_inline_audio_badge(
                            SharedString::from(format!("compact-bar-ovr-{}", p.key)),
                            label,
                            p.voice_locally_muted,
                            false,
                        ))
                    },
                )
                .when(p.is_sharing_screen && p.has_screenshare_audio, |chip| {
                    if p.is_local {
                        chip.child(mono_screenshare_audio_badge())
                    } else {
                        let audio_label = p
                            .screenshare_audio_badge
                            .clone()
                            .unwrap_or_else(|| "[AUDIO]".to_owned());
                        chip.child(
                            mono_inline_audio_badge(
                                SharedString::from(format!("compact-bar-aud-{}", p.key)),
                                audio_label,
                                p.screenshare_audio_locally_muted,
                                true,
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_participant_volume_mixer(
                                        pid_audio.clone(),
                                        f32::from(ev.position.x),
                                        f32::from(ev.position.y),
                                        cx,
                                    );
                                }),
                            ),
                        )
                    }
                })
                .when(!p.is_local, |chip| {
                    chip.child(
                        mono_toggle_button(
                            SharedString::from(format!("compact-bar-vol-{}", p.key)),
                            "[VOL]",
                            mixer_open,
                        )
                        .px(px(4.0))
                        .py(px(1.0))
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.toggle_participant_volume_mixer(
                                    pid_vol.clone(),
                                    f32::from(ev.position.x),
                                    f32::from(ev.position.y),
                                    cx,
                                );
                            }),
                        ),
                    )
                })
                .into_any_element()
        })
        .collect();

    div()
        .id("compact-audio-call-bar")
        .flex_shrink_0()
        .w_full()
        .px(px(spacing::SPACE_4))
        .py(px(spacing::SPACE_2))
        .bg(mono_rgb(palette::BG_VOID))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .child(
                    div()
                        .flex_shrink_0()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .font_weight(FontWeight::BOLD)
                        .text_color(status_color)
                        .child(status_label),
                )
                .child(mono_call_e2ee_badge(rtc.telemetry.e2ee_status.clone()).flex_shrink_0())
                .when_some(rtt_chip, |row, (rtt_text, rtt_color)| {
                    row.child(
                        div()
                            .flex_shrink_0()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rtt_color)
                            .child(SharedString::from(rtt_text)),
                    )
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .min_w_0()
                        .overflow_hidden()
                        .children(participant_chips),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .flex_shrink_0()
                .child(
                    mono_ghost_button("stage-expand-btn", "[EXPAND]").on_click(cx.listener(
                        |this, _, window, cx| {
                            this.set_call_stage_expanded(true, window, cx);
                        },
                    )),
                ),
        )
        .into_any_element()
}

const PREVIEW_CONTEXT_MENU_WIDTH: f32 = 188.0;
const PREVIEW_CONTEXT_MENU_HEIGHT: f32 = 74.0;
const PREVIEW_CONTEXT_MENU_MARGIN: f32 = 8.0;

/// Clamps a right-click context menu coordinate so it never overflows `viewport_size`.
#[inline]
pub fn clamp_context_menu_position(
    raw_x: f32,
    raw_y: f32,
    menu_w: f32,
    menu_h: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> (f32, f32) {
    let max_x =
        (viewport_w - menu_w - PREVIEW_CONTEXT_MENU_MARGIN).max(PREVIEW_CONTEXT_MENU_MARGIN);
    let max_y =
        (viewport_h - menu_h - PREVIEW_CONTEXT_MENU_MARGIN).max(PREVIEW_CONTEXT_MENU_MARGIN);
    (
        raw_x.clamp(PREVIEW_CONTEXT_MENU_MARGIN, max_x),
        raw_y.clamp(PREVIEW_CONTEXT_MENU_MARGIN, max_y),
    )
}

/// Renders the primary Call Stage (used directly in Layout B and as an expandable stage in Layouts A & C).
pub fn render_call_stage(
    shell: &mut RatrixShell,
    right_hud_control: Option<AnyElement>,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let rtc = shell.rtc_state().clone();
    let app_state = shell.state();
    let is_active = rtc.connection.is_active();
    let stage_status_color = call_connection_semantic_hue(&rtc.connection)
        .map(|hue| semantic_rgb(semantic::tone(hue).fg))
        .unwrap_or_else(|| mono_rgb(palette::TEXT_PRIMARY));
    let stage_quality_hue = if is_active {
        classify_call_quality(rtc.telemetry.rtt_ms, rtc.telemetry.packet_loss_pct).semantic_hue()
    } else {
        None
    };
    let stage_quality_color = stage_quality_hue
        .map(|hue| semantic_rgb(semantic::tone(hue).fg))
        .unwrap_or_else(|| mono_rgb(palette::TEXT_SECONDARY));
    let is_connected = matches!(rtc.connection, UiCallConnectionState::Connected);
    let is_sharing = rtc.active_screenshare.is_some();
    let active_room_id = app_state.active_room_id.clone();
    let call_room_label = resolve_call_room_display_name(
        app_state,
        rtc.active_room_id.as_deref().filter(|_| is_active),
    );
    let call_room_is_direct = rtc
        .active_room_id
        .as_deref()
        .and_then(|cid| app_state.rooms.iter().find(|r| r.id == cid))
        .is_some_and(|r| r.is_direct);
    let outgoing_ringing = is_active
        && shell.outgoing_ringing_room_id.as_deref() == rtc.active_room_id.as_deref()
        && rtc.active_room_id.is_some();
    let standby_room_label = resolve_call_room_display_name(app_state, None);

    let compact_summary = rtc.telemetry.format_compact_summary();
    let hud_line = rtc.telemetry.format_hud_line();
    let hud_expanded = shell.telemetry_hud_expanded;
    let has_video = shell.active_video_stream.is_some();
    let in_stage_fullscreen = shell.is_viewing_stage_fullscreen();
    let fs_chrome_visible = shell.is_fullscreen_chrome_visible();
    let fs_health_pill = in_stage_fullscreen
        .then(|| shell.active_connection_health_pill())
        .flatten();
    let is_local_preview = shell
        .active_video_stream
        .as_ref()
        .is_some_and(is_local_preview_stream_key);
    let focused_remote_track_id = shell
        .active_video_stream
        .as_ref()
        .filter(|k| !is_local_preview_stream_key(k))
        .map(|k| k.1.clone());
    let is_watching_preview = shell.is_watching_local_preview();
    let multi_streams = shell.available_video_streams.clone();
    let local_audio_badge = should_show_local_screenshare_audio_badge(&rtc);
    let header_audio_badge =
        should_show_stage_header_audio_badge(&rtc, shell.active_video_stream.as_ref());
    let own_user_id = app_state.auth.user_id().map(str::to_owned);
    let remote_participants = remote_participants_for_mixer(&rtc, own_user_id.as_deref());
    let remote_participant_count = remote_participants.len();
    let focused_remote_participant = shell
        .active_video_stream
        .as_ref()
        .filter(|k| !is_local_preview_stream_key(k))
        .and_then(|k| rtc.participants.get(&k.0))
        .filter(|p| can_open_participant_mixer(p, &rtc, own_user_id.as_deref()))
        .cloned();
    let focused_remote_label = focused_remote_participant
        .as_ref()
        .map(|p| p.display_name.clone());
    let focused_remote_id = focused_remote_participant
        .as_ref()
        .map(|p| p.participant_id.clone());
    let focused_remote_voice_override = focused_remote_participant.as_ref().and_then(|p| {
        format_remote_voice_override_badge(p.voice_gain(), p.voice_locally_muted())
            .map(|label| (label, p.voice_locally_muted()))
    });
    let focused_remote_audio_badge = focused_remote_participant.as_ref().and_then(|p| {
        format_remote_screenshare_audio_badge(
            should_show_remote_screenshare_audio_badge(p),
            p.screenshare_audio_gain(),
            p.screenshare_audio_locally_muted(),
        )
        .map(|label| (label, p.screenshare_audio_locally_muted()))
    });
    let focused_remote_mixer_open = focused_remote_id
        .as_deref()
        .is_some_and(|pid| shell.is_participant_volume_mixer_open_for(pid));
    let show_header_remote_controls = should_show_header_remote_stream_controls(
        has_video,
        is_local_preview,
        focused_remote_participant.is_some(),
    );
    let audio_warning_msg = shell
        .screenshare_audio_warning
        .active_message()
        .map(str::to_owned);
    let generic_rtc_error =
        should_show_generic_rtc_error(rtc.last_error.as_deref(), audio_warning_msg.as_deref())
            .map(str::to_owned);

    let mut fullscreen_canvas_overlay_left: Option<AnyElement> = None;
    let is_popped_out = !is_local_preview
        && should_show_popout_placeholder(
            shell.active_video_stream.as_ref(),
            shell.popped_out_stream_key.as_ref(),
        );
    let stage_canvas: AnyElement = if has_video && is_popped_out {
        let remote_name = focused_remote_label
            .clone()
            .unwrap_or_else(|| "Remote Stream".to_owned());
        let active_key = shell.active_video_stream.clone();
        div()
            .id("stage-popout-placeholder")
            .relative()
            .flex_1()
            .min_h(px(120.0))
            .w_full()
            .overflow_hidden()
            .bg(mono_rgb(palette::BG_VOID))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(spacing::SPACE_3))
            .p(px(spacing::SPACE_4))
            .child(
                div()
                    .px(px(spacing::SPACE_4))
                    .py(px(spacing::SPACE_3))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_SM))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(format!(
                                "STREAM POPPED OUT · {remote_name}"
                            ))),
                    )
                    .child(
                        div()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child("Playing in a separate window — right-click video for audio & controls."),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                mono_toggle_button(
                                    "stage-popout-dock-back-btn",
                                    "[DOCK BACK]",
                                    false,
                                )
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.dock_back_remote_video(window, cx);
                                })),
                            )
                            .when_some(active_key, |row, (pid, tid)| {
                                row.child(
                                    mono_ghost_button(
                                        "stage-popout-stop-watching-btn",
                                        "[STOP WATCHING]",
                                    )
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.set_remote_video_watching(
                                            pid.clone(),
                                            tid.clone(),
                                            false,
                                            window,
                                            cx,
                                        );
                                    })),
                                )
                            }),
                    ),
            )
            .into_any_element()
    } else if has_video {
        if is_local_preview && in_stage_fullscreen {
            fullscreen_canvas_overlay_left = Some(
                div()
                    .id("stage-fs-canvas-overlay")
                    .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                        this.set_fullscreen_chrome_hovered(
                            FullscreenChromeRegion::CanvasOverlay,
                            *hovered,
                            window,
                            cx,
                        );
                    }))
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .child(
                        div()
                            .px(px(spacing::SPACE_2))
                            .py(px(2.0))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .border_1()
                            .border_color(mono_rgb(palette::BORDER_STRONG))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child("LOCAL PREVIEW · Right-click to hide"),
                    )
                    .when(local_audio_badge, |row| {
                        row.child(mono_screenshare_audio_badge())
                    })
                    .into_any_element(),
            );
        } else if !is_local_preview && in_stage_fullscreen {
            if let Some(remote_p) = focused_remote_participant.clone() {
                let remote_name = remote_p.display_name.clone();
                let pid_audio = remote_p.participant_id.clone();
                let pid_vol = remote_p.participant_id.clone();
                let pid_pop = remote_p.participant_id.clone();
                let pop_name = remote_p.display_name.clone();
                let pid_stop = remote_p.participant_id.clone();
                let stop_tid = focused_remote_track_id
                    .clone()
                    .or_else(|| remote_p.published_video_track_id().map(str::to_owned));
                let pop_tid = stop_tid.clone();
                let audio_badge = focused_remote_audio_badge.clone();
                fullscreen_canvas_overlay_left = Some(
                    div()
                        .id("stage-fs-canvas-overlay")
                        .on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                            this.set_fullscreen_chrome_hovered(
                                FullscreenChromeRegion::CanvasOverlay,
                                *hovered,
                                window,
                                cx,
                            );
                        }))
                        .min_w_0()
                        .overflow_hidden()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            div()
                                .min_w_0()
                                .truncate()
                                .px(px(spacing::SPACE_2))
                                .py(px(2.0))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .border_1()
                                .border_color(mono_rgb(palette::BORDER_STRONG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .child(SharedString::from(format!("STREAM · {remote_name}"))),
                        )
                        .when_some(audio_badge, |row, (label, muted)| {
                            row.child(
                                mono_inline_audio_badge(
                                    "stage-canvas-remote-audio-badge",
                                    label,
                                    muted,
                                    true,
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_participant_volume_mixer(
                                            pid_audio.clone(),
                                            f32::from(ev.position.x),
                                            f32::from(ev.position.y),
                                            cx,
                                        );
                                    }),
                                ),
                            )
                        })
                        .child(
                            mono_toggle_button(
                                "stage-canvas-remote-vol-btn",
                                "[VOL]",
                                focused_remote_mixer_open,
                            )
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(4.0))
                            .py(px(1.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_participant_volume_mixer(
                                        pid_vol.clone(),
                                        f32::from(ev.position.x),
                                        f32::from(ev.position.y),
                                        cx,
                                    );
                                }),
                            ),
                        )
                        .when_some(pop_tid, |row, track_id| {
                            row.child(
                                mono_ghost_button("stage-canvas-popout-btn", "[POP OUT]")
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .px(px(4.0))
                                    .py(px(1.0))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, window, cx| {
                                            cx.stop_propagation();
                                            this.pop_out_remote_video(
                                                (pid_pop.clone(), track_id.clone()),
                                                pop_name.clone(),
                                                window,
                                                cx,
                                            );
                                        }),
                                    ),
                            )
                        })
                        .when_some(stop_tid, |row, track_id| {
                            row.child(
                                mono_ghost_button(
                                    "stage-canvas-stop-watching-btn",
                                    "[STOP WATCHING]",
                                )
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .px(px(4.0))
                                .py(px(1.0))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, window, cx| {
                                        cx.stop_propagation();
                                        this.set_remote_video_watching(
                                            pid_stop.clone(),
                                            track_id.clone(),
                                            false,
                                            window,
                                            cx,
                                        );
                                    }),
                                ),
                            )
                        })
                        .into_any_element(),
                );
            }
        }
        let (zoom_hud_state, is_zoomed, is_zoom_dragging) = {
            let vp = shell.video_viewport.read(cx);
            (vp.zoom_hud_state(), vp.is_zoomed(), vp.is_zoom_dragging())
        };
        let has_dual_live_strip = should_show_dual_share_live_strip(&rtc);
        let zoom_hud_bottom =
            call_stage_zoom_hud_bottom_offset(in_stage_fullscreen, fs_chrome_visible)
                + if in_stage_fullscreen && fs_chrome_visible && has_dual_live_strip {
                    34.0
                } else {
                    0.0
                };
        let zoom_viewport_for_reset = shell.video_viewport.clone();

        div()
            .id("stage-video-canvas")
            .relative()
            .flex_1()
            .min_h(px(120.0))
            .w_full()
            .overflow_hidden()
            .bg(mono_rgb(palette::BG_VOID))
            .when(is_zoom_dragging, |canvas| {
                canvas.cursor(CursorStyle::ClosedHand)
            })
            .when(is_zoomed && !is_zoom_dragging, |canvas| {
                canvas.cursor(CursorStyle::OpenHand)
            })
            .on_scroll(cx.listener(|this, ev: &ScrollEvent, window, cx| {
                cx.stop_propagation();
                this.handle_stream_zoom_scroll(ev, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Middle,
                cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.reset_zoom(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, ev: &MouseDownEvent, window, cx| {
                    if ev.click_count >= 2 {
                        cx.stop_propagation();
                        if this.video_viewport.read(cx).is_zoomed() {
                            this.reset_zoom(cx);
                        } else {
                            this.toggle_stage_fullscreen(window, cx);
                        }
                    } else if this.video_viewport.read(cx).is_zoomed() {
                        cx.stop_propagation();
                        this.start_stream_zoom_drag(
                            f32::from(ev.position.x),
                            f32::from(ev.position.y),
                            cx,
                        );
                    }
                }),
            )
            .child(shell.video_viewport.clone())
            .when_some(zoom_hud_state, |canvas, hud| {
                let vp_reset = zoom_viewport_for_reset.clone();
                canvas.child(render_stream_zoom_hud(
                    "stage-stream",
                    hud,
                    zoom_hud_bottom,
                    move |_, cx| {
                        vp_reset.update(cx, |vp, cx| {
                            vp.reset_zoom(cx);
                        });
                    },
                ))
            })
            .when(is_local_preview, |canvas| {
                canvas
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_local_preview_context_menu(
                                f32::from(ev.position.x),
                                f32::from(ev.position.y),
                                cx,
                            );
                        }),
                    )
                    .when(!in_stage_fullscreen, |canvas| {
                        canvas.child(
                            div()
                                .absolute()
                                .top(px(spacing::SPACE_2))
                                .left(px(spacing::SPACE_2))
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    div()
                                        .px(px(spacing::SPACE_2))
                                        .py(px(2.0))
                                        .bg(mono_rgb(palette::BG_ELEVATED))
                                        .border_1()
                                        .border_color(mono_rgb(palette::BORDER_STRONG))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .child("LOCAL PREVIEW · Right-click to hide"),
                                )
                                .when(local_audio_badge, |row| {
                                    row.child(mono_screenshare_audio_badge())
                                }),
                        )
                    })
            })
            .when_some(
                (!is_local_preview)
                    .then_some(focused_remote_participant.clone())
                    .flatten(),
                |canvas, remote_p| {
                    let remote_name = remote_p.display_name.clone();
                    let pid_ctx = remote_p.participant_id.clone();
                    let ctx_name = remote_p.display_name.clone();
                    let pid_audio = remote_p.participant_id.clone();
                    let pid_vol = remote_p.participant_id.clone();
                    let pid_pop = remote_p.participant_id.clone();
                    let pop_name = remote_p.display_name.clone();
                    let pid_stop = remote_p.participant_id.clone();
                    let stop_tid = focused_remote_track_id
                        .clone()
                        .or_else(|| remote_p.published_video_track_id().map(str::to_owned));
                    let ctx_tid = stop_tid.clone();
                    let pop_tid = stop_tid.clone();
                    let audio_badge = focused_remote_audio_badge.clone();
                    canvas
                        .on_mouse_down(
                            MouseButton::Right,
                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                this.open_remote_stream_context_menu(
                                    pid_ctx.clone(),
                                    ctx_tid.clone(),
                                    ctx_name.clone(),
                                    f32::from(ev.position.x),
                                    f32::from(ev.position.y),
                                    cx,
                                );
                            }),
                        )
                        .when(!in_stage_fullscreen, |canvas| {
                            canvas.child(
                                div()
                                    .absolute()
                                    .top(px(spacing::SPACE_2))
                                    .left(px(spacing::SPACE_2))
                                    .right(px(spacing::SPACE_2))
                                    .overflow_hidden()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .truncate()
                                            .px(px(spacing::SPACE_2))
                                            .py(px(2.0))
                                            .bg(mono_rgb(palette::BG_ELEVATED))
                                            .border_1()
                                            .border_color(mono_rgb(palette::BORDER_STRONG))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(mono_rgb(palette::PURE_WHITE))
                                            .child(SharedString::from(format!(
                                                "STREAM · {remote_name}"
                                            ))),
                                    )
                                    .when_some(audio_badge, |row, (label, muted)| {
                                        row.child(
                                            mono_inline_audio_badge(
                                                "stage-canvas-remote-audio-badge",
                                                label,
                                                muted,
                                                true,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(
                                                    move |this, ev: &MouseDownEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        this.toggle_participant_volume_mixer(
                                                            pid_audio.clone(),
                                                            f32::from(ev.position.x),
                                                            f32::from(ev.position.y),
                                                            cx,
                                                        );
                                                    },
                                                ),
                                            ),
                                        )
                                    })
                                    .child(
                                        mono_toggle_button(
                                            "stage-canvas-remote-vol-btn",
                                            "[VOL]",
                                            focused_remote_mixer_open,
                                        )
                                        .flex_shrink_0()
                                        .whitespace_nowrap()
                                        .px(px(4.0))
                                        .py(px(1.0))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                cx.stop_propagation();
                                                this.toggle_participant_volume_mixer(
                                                    pid_vol.clone(),
                                                    f32::from(ev.position.x),
                                                    f32::from(ev.position.y),
                                                    cx,
                                                );
                                            }),
                                        ),
                                    )
                                    .when_some(pop_tid, |row, track_id| {
                                        row.child(
                                            mono_ghost_button(
                                                "stage-canvas-popout-btn",
                                                "[POP OUT]",
                                            )
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .px(px(4.0))
                                            .py(px(1.0))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    this.pop_out_remote_video(
                                                        (pid_pop.clone(), track_id.clone()),
                                                        pop_name.clone(),
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                    })
                                    .when_some(stop_tid, |row, track_id| {
                                        row.child(
                                            mono_ghost_button(
                                                "stage-canvas-stop-watching-btn",
                                                "[STOP WATCHING]",
                                            )
                                            .flex_shrink_0()
                                            .whitespace_nowrap()
                                            .px(px(4.0))
                                            .py(px(1.0))
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, window, cx| {
                                                    cx.stop_propagation();
                                                    this.set_remote_video_watching(
                                                        pid_stop.clone(),
                                                        track_id.clone(),
                                                        false,
                                                        window,
                                                        cx,
                                                    );
                                                }),
                                            ),
                                        )
                                    }),
                            )
                        })
                },
            )
            .into_any_element()
    } else if is_active {
        let participant_cards: Vec<AnyElement> = remote_participants
            .iter()
            .map(|p| {
                let glyph = if p.is_speaking { "●" } else { "○" };
                let is_server_muted = rtc
                    .active_room_id
                    .as_deref()
                    .is_some_and(|rid| is_user_server_muted_in_room(app_state, rid, &p.user_id));
                let mut tags: Vec<&'static str> = Vec::with_capacity(3);
                if !is_server_muted {
                    tags.push(if p.mic_muted_remotely {
                        "Mic Off"
                    } else {
                        "Voice"
                    });
                }
                if p.has_screenshare_video {
                    tags.push("Screen");
                }
                tags.push(if p.e2ee_key_installed { "E2EE" } else { "Sync" });
                let show_remote_audio = should_show_remote_screenshare_audio_badge(p);
                let voice_ovr =
                    format_remote_voice_override_badge(p.voice_gain(), p.voice_locally_muted());
                let stream_aud_badge = format_remote_screenshare_audio_badge(
                    show_remote_audio,
                    p.screenshare_audio_gain(),
                    p.screenshare_audio_locally_muted(),
                );
                let mixer_open = shell.is_participant_volume_mixer_open_for(&p.participant_id);
                let watch_action = resolve_remote_video_watch_action(
                    p.published_video_track_id(),
                    p.is_watching_screenshare_video(),
                );
                let pid_watch = p.participant_id.clone();
                let pid_ctx = p.participant_id.clone();
                let pid_aud = p.participant_id.clone();
                let pid_vol = p.participant_id.clone();
                div()
                    .id(SharedString::from(format!(
                        "stage-peer-card-{}",
                        p.participant_id
                    )))
                    .py(px(spacing::SPACE_2))
                    .pr(px(spacing::SPACE_3))
                    .pl(px(if p.is_speaking {
                        spacing::SPACE_3 - 2.0
                    } else {
                        spacing::SPACE_3
                    }))
                    .w(px(236.0))
                    .bg(mono_rgb(if p.is_speaking {
                        palette::BG_HOVER
                    } else {
                        palette::BG_ELEVATED
                    }))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_SUBTLE))
                    .when(p.is_speaking, |c| {
                        c.border_l_2()
                            .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    })
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.open_participant_volume_mixer(
                                pid_ctx.clone(),
                                f32::from(ev.position.x),
                                f32::from(ev.position.y),
                                cx,
                            );
                        }),
                    )
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_MICRO))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .min_w_0()
                                    .flex_1()
                                    .truncate()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_SM))
                                    .font_weight(if p.is_speaking {
                                        FontWeight::BOLD
                                    } else {
                                        FontWeight::MEDIUM
                                    })
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child(SharedString::from(format!(
                                        "{glyph} {}",
                                        p.display_name
                                    ))),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .flex_shrink_0()
                                    .when(p.has_screenshare_video, |badges| {
                                        badges.child(
                                            div()
                                                .px(px(3.0))
                                                .bg(mono_rgb(palette::PURE_WHITE))
                                                .text_color(mono_rgb(palette::INVERT_FG))
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .font_weight(FontWeight::BOLD)
                                                .child("LIVE"),
                                        )
                                    })
                                    .when_some(stream_aud_badge, |badges, label| {
                                        badges.child(
                                            mono_inline_audio_badge(
                                                SharedString::from(format!(
                                                    "stage-card-aud-{}",
                                                    p.participant_id
                                                )),
                                                label,
                                                p.screenshare_audio_locally_muted(),
                                                true,
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(
                                                    move |this, ev: &MouseDownEvent, _, cx| {
                                                        cx.stop_propagation();
                                                        this.toggle_participant_volume_mixer(
                                                            pid_aud.clone(),
                                                            f32::from(ev.position.x),
                                                            f32::from(ev.position.y),
                                                            cx,
                                                        );
                                                    },
                                                ),
                                            ),
                                        )
                                    })
                                    .child(
                                        mono_toggle_button(
                                            SharedString::from(format!(
                                                "stage-card-vol-{}",
                                                p.participant_id
                                            )),
                                            "[VOL]",
                                            mixer_open,
                                        )
                                        .px(px(4.0))
                                        .py(px(1.0))
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                                cx.stop_propagation();
                                                this.toggle_participant_volume_mixer(
                                                    pid_vol.clone(),
                                                    f32::from(ev.position.x),
                                                    f32::from(ev.position.y),
                                                    cx,
                                                );
                                            }),
                                        ),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .when(is_server_muted, |row| {
                                        row.child(
                                            div()
                                                .flex_shrink_0()
                                                .whitespace_nowrap()
                                                .px(px(3.0))
                                                .bg(semantic_rgb(semantic::DANGER_BG))
                                                .border_1()
                                                .border_color(semantic_rgb(semantic::DANGER_BORDER))
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(semantic_rgb(semantic::DANGER_FG))
                                                .child("Server Muted"),
                                        )
                                    })
                                    .child(
                                        div()
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                            .child(SharedString::from(tags.join(" · "))),
                                    ),
                            )
                            .when_some(voice_ovr, |row, label| {
                                row.child(mono_inline_audio_badge(
                                    SharedString::from(format!(
                                        "stage-card-ovr-{}",
                                        p.participant_id
                                    )),
                                    label,
                                    p.voice_locally_muted(),
                                    false,
                                ))
                            }),
                    )
                    .when(watch_action != RemoteVideoWatchAction::None, |card| {
                        let pid_btn = pid_watch.clone();
                        let btn = match watch_action.clone() {
                            RemoteVideoWatchAction::Watching { track_id } => mono_ghost_button(
                                SharedString::from(format!(
                                    "stage-card-watch-{}",
                                    p.participant_id
                                )),
                                "[STOP WATCHING]",
                            )
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(4.0))
                            .py(px(1.0))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_remote_video_watching(
                                    pid_btn.clone(),
                                    track_id.clone(),
                                    false,
                                    window,
                                    cx,
                                );
                            }))
                            .into_any_element(),
                            RemoteVideoWatchAction::Stopped { track_id } => mono_toggle_button(
                                SharedString::from(format!(
                                    "stage-card-watch-{}",
                                    p.participant_id
                                )),
                                "[WATCH STREAM]",
                                false,
                            )
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .px(px(4.0))
                            .py(px(1.0))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.set_remote_video_watching(
                                    pid_btn.clone(),
                                    track_id.clone(),
                                    true,
                                    window,
                                    cx,
                                );
                            }))
                            .into_any_element(),
                            RemoteVideoWatchAction::None => unreachable!(),
                        };
                        card.child(div().flex().items_center().justify_end().child(btn))
                    })
                    .into_any_element()
            })
            .collect();

        div()
            .id("stage-active-canvas")
            .flex_1()
            .min_h(px(120.0))
            .w_full()
            .overflow_y_scroll()
            .p(px(spacing::SPACE_4))
            .bg(mono_rgb(palette::BG_VOID))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(spacing::SPACE_3))
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_MD))
                    .font_weight(FontWeight::BOLD)
                    .text_color(stage_status_color)
                    .child(SharedString::from(format!(
                        "● {} · {}",
                        rtc.connection.tag(),
                        call_room_label
                    ))),
            )
            .when_some(rtc.active_screenshare.as_ref(), |col, share| {
                col.child(
                    div()
                        .id("stage-local-preview-standby-card")
                        .cursor_pointer()
                        .px(px(spacing::SPACE_3))
                        .py(px(spacing::SPACE_2))
                        .bg(mono_rgb(palette::BG_ELEVATED))
                        .border_1()
                        .border_color(mono_rgb(palette::BORDER_STRONG))
                        .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap(px(spacing::SPACE_MICRO))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.set_local_preview_watching(true, window, cx);
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(spacing::SPACE_1))
                                .child(
                                    div()
                                        .text_color(mono_rgb(palette::PURE_WHITE))
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_XS))
                                        .font_weight(FontWeight::BOLD)
                                        .child(SharedString::from(format!(
                                            "Broadcasting · {} {} {} · {}",
                                            share.config.codec.label(),
                                            share.config.resolution.label(),
                                            share.config.fps.label(),
                                            share.selected_encoder_backend.short_tag(),
                                        ))),
                                )
                                .when(local_audio_badge, |row| {
                                    row.child(mono_screenshare_audio_badge())
                                }),
                        )
                        .child(
                            div()
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .child("Local preview hidden — click to watch"),
                        ),
                )
            })
            .when(participant_cards.is_empty(), |col| {
                let waiting_label = format_stage_waiting_label(
                    call_room_is_direct,
                    &call_room_label,
                    outgoing_ringing,
                );
                col.child(
                    div()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_XS))
                        .text_color(mono_rgb(palette::TEXT_MUTED))
                        .child(SharedString::from(waiting_label)),
                )
            })
            .when(!participant_cards.is_empty(), |col| {
                col.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_center()
                        .gap(px(spacing::SPACE_2))
                        .children(participant_cards),
                )
            })
            .into_any_element()
    } else {
        let join_room_id = active_room_id.clone();
        let can_join = crate::layouts::shared::can_join_call_in_room(is_active, &join_room_id)
            && can_local_join_call_in_room(app_state, &rtc, &join_room_id);
        div()
            .flex_1()
            .min_h(px(136.0))
            .w_full()
            .overflow_hidden()
            .px(px(spacing::SPACE_4))
            .py(px(spacing::SPACE_3))
            .bg(mono_rgb(palette::BG_VOID))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(spacing::SPACE_2))
            .child(
                div()
                    .font_family(typography::FONT_TABULAR_MONO)
                    .text_size(px(typography::TEXT_MD))
                    .font_weight(FontWeight::BOLD)
                    .text_color(mono_rgb(palette::PURE_WHITE))
                    .child("Call Stage · Standby"),
            )
            .child(
                div()
                    .w_full()
                    .text_center()
                    .font_family(typography::FONT_UI_SANS)
                    .text_size(px(typography::TEXT_SM))
                    .text_color(mono_rgb(palette::TEXT_SECONDARY))
                    .child("48 kHz Opus voice, hardware screenshare, and per-participant AES-GCM E2EE."),
            )
            .when(can_join, |col| {
                col.child(
                    mono_cta_button(
                        "stage-idle-join-btn",
                        SharedString::from(format!("Join {standby_room_label}")),
                        true,
                    )
                    .on_click(cx.listener(move |this, _, _, _| {
                        this.join_call_in_room(join_room_id.clone());
                    })),
                )
            })
            .into_any_element()
    };

    let is_ptt = matches!(rtc.voice_input_mode, UiVoiceInputMode::PushToTalk { .. });
    let show_primary_call_controls = !matches!(app_state.layout, LayoutMode::LayoutA);
    let rack_enc_active =
        shell.encoder_rack_open && shell.encoder_rack_form.tab == EncoderRackTab::Encoder;
    let rack_mix_active =
        shell.encoder_rack_open && shell.encoder_rack_form.tab == EncoderRackTab::Mixer;
    let rack_sb_active =
        shell.encoder_rack_open && shell.encoder_rack_form.tab == EncoderRackTab::Soundboard;
    let join_room_for_bar = active_room_id;

    let header_room_label = if is_active {
        format!("● {} · {call_room_label}", rtc.connection.tag())
    } else {
        format!("Standby · {standby_room_label}")
    };

    let header_bar = div()
        .id("stage-fs-top-bar")
        .when(in_stage_fullscreen, |bar| {
            bar.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                this.set_fullscreen_chrome_hovered(
                    FullscreenChromeRegion::TopBar,
                    *hovered,
                    window,
                    cx,
                );
            }))
        })
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .h(px(spacing::ROOM_HEADER_HEIGHT))
        .flex_shrink_0()
        .px(px(spacing::SPACE_3))
        .bg(mono_rgb(palette::BG_VOID))
        .border_b_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_2))
                .min_w_0()
                .flex_1()
                .overflow_hidden()
                .child(
                    div()
                        .min_w_0()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(typography::TEXT_SM))
                        .font_weight(FontWeight::BOLD)
                        .text_color(if is_active {
                            stage_status_color
                        } else {
                            mono_rgb(palette::TEXT_PRIMARY)
                        })
                        .child(SharedString::from(header_room_label)),
                )
                .when(!compact_summary.is_empty(), |row| {
                    row.child(
                        div()
                            .min_w_0()
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(stage_quality_color)
                            .child(SharedString::from(compact_summary)),
                    )
                })
                .when_some(
                    show_header_remote_controls
                        .then_some(focused_remote_label.clone())
                        .flatten(),
                    |row, remote_name| {
                        row.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .child(SharedString::from(format!("STREAM: {remote_name}"))),
                        )
                    },
                )
                .when(is_active, |row| {
                    row.child(
                        mono_call_e2ee_badge(rtc.telemetry.e2ee_status.clone()).flex_shrink_0(),
                    )
                })
                .when_some(focused_remote_voice_override, |row, (label, muted)| {
                    row.child(mono_inline_audio_badge(
                        "stage-hdr-remote-voice-ovr",
                        label,
                        muted,
                        false,
                    ))
                })
                .when(show_header_remote_controls && header_audio_badge, |row| {
                    if let (Some(pid), Some((label, muted))) = (
                        focused_remote_id.clone(),
                        focused_remote_audio_badge.clone(),
                    ) {
                        row.child(
                            mono_inline_audio_badge(
                                "stage-hdr-remote-audio-badge",
                                label,
                                muted,
                                true,
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_participant_volume_mixer(
                                        pid.clone(),
                                        f32::from(ev.position.x),
                                        f32::from(ev.position.y),
                                        cx,
                                    );
                                }),
                            ),
                        )
                    } else {
                        row.child(mono_screenshare_audio_badge())
                    }
                })
                .when_some(
                    show_header_remote_controls
                        .then_some(focused_remote_id.clone())
                        .flatten(),
                    |row, pid| {
                        row.child(
                            mono_toggle_button(
                                "stage-hdr-remote-vol-btn",
                                "[VOL]",
                                focused_remote_mixer_open,
                            )
                            .flex_shrink_0()
                            .px(px(4.0))
                            .py(px(1.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.toggle_participant_volume_mixer(
                                        pid.clone(),
                                        f32::from(ev.position.x),
                                        f32::from(ev.position.y),
                                        cx,
                                    );
                                }),
                            ),
                        )
                    },
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .flex_shrink_0()
                .when(is_sharing, |row| {
                    row.child(
                        mono_toggle_button(
                            "stage-preview-toggle-btn",
                            "Preview",
                            is_watching_preview,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_local_screenshare_preview(window, cx);
                        })),
                    )
                })
                .child(
                    mono_toggle_button(
                        "stage-telemetry-toggle-btn",
                        if hud_expanded { "Stats ▾" } else { "Stats" },
                        hud_expanded,
                    )
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.toggle_telemetry_hud(cx);
                    })),
                )
                .when(is_active, |row| {
                    let fs_active = shell.stage_fullscreen;
                    row.child(
                        mono_toggle_button(
                            "stage-fullscreen-btn",
                            if fs_active {
                                "[EXIT FS]"
                            } else {
                                "[FULLSCREEN]"
                            },
                            fs_active,
                        )
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.toggle_stage_fullscreen(window, cx);
                        })),
                    )
                })
                .children(right_hud_control),
        );

    let telemetry_strip = hud_expanded.then(|| {
        let quality_border = stage_quality_hue
            .map(|hue| semantic_rgb(semantic::tone(hue).fg))
            .unwrap_or_else(|| mono_rgb(palette::BORDER_STRONG));
        let quality_tag = match stage_quality_hue {
            Some(ratrix_theme::SemanticHue::Ok) => Some("[GOOD]"),
            Some(ratrix_theme::SemanticHue::Warn) => Some("[DEGRADED]"),
            Some(ratrix_theme::SemanticHue::Danger) => Some("[POOR]"),
            None => None,
        };
        div()
            .id("stage-fs-telemetry-strip")
            .when(in_stage_fullscreen, |bar| {
                bar.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    this.set_fullscreen_chrome_hovered(
                        FullscreenChromeRegion::TelemetryStrip,
                        *hovered,
                        window,
                        cx,
                    );
                }))
            })
            .w_full()
            .flex_shrink_0()
            .bg(mono_rgb(palette::BG_BASE))
            .border_b_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .child(
                div()
                    .w_full()
                    .pl(px(spacing::SPACE_3 - 2.0))
                    .pr(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_1))
                    .border_l_2()
                    .border_color(quality_border)
                    .flex()
                    .items_center()
                    .gap(px(spacing::SPACE_2))
                    .overflow_hidden()
                    .when_some(quality_tag, |row, tag| {
                        row.child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(stage_quality_color)
                                .child(tag),
                        )
                    })
                    .child(
                        div()
                            .min_w_0()
                            .flex_1()
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_SECONDARY))
                            .child(SharedString::from(hud_line)),
                    ),
            )
    });

    let audio_warning_degraded = shell.screenshare_audio_warning.is_active_degraded();
    let audio_warning_banner = audio_warning_msg.map(|msg| {
        let banner_tag = if audio_warning_degraded {
            "[AUDIO LOOPBACK DEGRADED]"
        } else {
            "[AUDIO CAPTURE UNAVAILABLE]"
        };
        div()
            .id("stage-fs-audio-warn")
            .when(in_stage_fullscreen, |bar| {
                bar.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    this.set_fullscreen_chrome_hovered(
                        FullscreenChromeRegion::AudioWarn,
                        *hovered,
                        window,
                        cx,
                    );
                }))
            })
            .w_full()
            .flex_shrink_0()
            .bg(semantic_rgb(semantic::WARN_BG))
            .border_b_1()
            .border_color(semantic_rgb(semantic::WARN_BORDER))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .pl(px(spacing::SPACE_3 - 2.0))
                    .pr(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .border_l_2()
                    .border_color(semantic_rgb(semantic::WARN_FG))
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .items_start()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(semantic_rgb(semantic::WARN_FG))
                                    .child(banner_tag),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .child(SharedString::from(msg)),
                            ),
                    )
                    .child(
                        mono_ghost_button("stage-dismiss-audio-warn-btn", "[DISMISS]")
                            .flex_shrink_0()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.dismiss_screenshare_audio_warning(cx);
                            })),
                    ),
            )
    });

    let mic_unavailable_msg = rtc.mic_unavailable_warning.as_deref().map(str::to_owned);
    let mic_warning_banner = mic_unavailable_msg.clone().map(|msg| {
        div()
            .id("stage-mic-unavail-warn")
            .when(in_stage_fullscreen, |bar| {
                bar.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    this.set_fullscreen_chrome_hovered(
                        FullscreenChromeRegion::MicWarn,
                        *hovered,
                        window,
                        cx,
                    );
                }))
            })
            .w_full()
            .flex_shrink_0()
            .bg(semantic_rgb(semantic::WARN_BG))
            .border_b_1()
            .border_color(semantic_rgb(semantic::WARN_BORDER))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .pl(px(spacing::SPACE_3 - 2.0))
                    .pr(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .border_l_2()
                    .border_color(semantic_rgb(semantic::WARN_FG))
                    .flex()
                    .items_start()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_shrink_0()
                            .whitespace_nowrap()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(semantic_rgb(semantic::WARN_FG))
                            .child("[NO MIC]"),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .whitespace_normal()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .child(SharedString::from(msg)),
                    ),
            )
    });

    let rtc_error_banner = generic_rtc_error.map(|err| {
        div()
            .id("stage-fs-rtc-err")
            .when(in_stage_fullscreen, |bar| {
                bar.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    this.set_fullscreen_chrome_hovered(
                        FullscreenChromeRegion::RtcError,
                        *hovered,
                        window,
                        cx,
                    );
                }))
            })
            .w_full()
            .flex_shrink_0()
            .bg(semantic_rgb(semantic::DANGER_BG))
            .border_b_1()
            .border_color(semantic_rgb(semantic::DANGER_BORDER))
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .pl(px(spacing::SPACE_3 - 2.0))
                    .pr(px(spacing::SPACE_3))
                    .py(px(spacing::SPACE_2))
                    .border_l_2()
                    .border_color(semantic_rgb(semantic::DANGER_FG))
                    .flex()
                    .items_start()
                    .justify_between()
                    .gap(px(spacing::SPACE_2))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .flex()
                            .items_start()
                            .gap(px(spacing::SPACE_1))
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .whitespace_nowrap()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(semantic_rgb(semantic::DANGER_FG))
                                    .child("[RTC ERROR]"),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .whitespace_normal()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                    .child(SharedString::from(err)),
                            ),
                    )
                    .child(
                        mono_ghost_button("stage-dismiss-err-btn", "Dismiss")
                            .flex_shrink_0()
                            .on_click(cx.listener(|this, _, _, _| {
                                this.dispatch_rtc(RtcViewCommand::DismissError);
                            })),
                    ),
            )
    });

    let multi_stream_bar = (multi_streams.len() > 1).then(|| {
        let active_key = shell.active_video_stream.clone();
        let chips: Vec<AnyElement> = multi_streams
            .into_iter()
            .enumerate()
            .map(|(idx, key)| {
                let is_sel = active_key.as_ref() == Some(&key);
                let label = format_stream_selector_label(&key, idx, &rtc);
                let key_for_click = key.clone();
                mono_toggle_button(
                    SharedString::from(format!("stage-stream-sel-{idx}")),
                    label,
                    is_sel,
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.select_video_stream(key_for_click.clone(), window, cx);
                }))
                .into_any_element()
            })
            .collect();
        div()
            .id("stage-fs-multi-stream-bar")
            .when(in_stage_fullscreen, |bar| {
                bar.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                    this.set_fullscreen_chrome_hovered(
                        FullscreenChromeRegion::MultiStreamBar,
                        *hovered,
                        window,
                        cx,
                    );
                }))
            })
            .w_full()
            .min_w_0()
            .flex_shrink_0()
            .px(px(spacing::SPACE_3))
            .py(px(spacing::SPACE_1))
            .bg(mono_rgb(palette::BG_ELEVATED))
            .border_b_1()
            .border_color(mono_rgb(palette::BORDER_SUBTLE))
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(spacing::SPACE_1))
            .children(chips)
    });

    let bottom_control_bar = div()
        .id("stage-fs-bottom-bar")
        .when(in_stage_fullscreen, |bar| {
            bar.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                this.set_fullscreen_chrome_hovered(
                    FullscreenChromeRegion::BottomBar,
                    *hovered,
                    window,
                    cx,
                );
            }))
        })
        .min_h(px(spacing::CALL_CONTROL_BAR_HEIGHT))
        .flex_shrink_0()
        .px(px(spacing::SPACE_3))
        .py(px(spacing::SPACE_1))
        .bg(mono_rgb(palette::BG_ELEVATED))
        .border_t_1()
        .border_color(mono_rgb(palette::BORDER_SUBTLE))
        .flex()
        .flex_wrap()
        .items_center()
        .justify_between()
        .gap(px(spacing::SPACE_2))
        .child(
            div()
                .flex()
                .flex_wrap()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .min_w_0()
                .when(show_primary_call_controls, |row| {
                    let mod_muted = rtc.mic_force_muted_by_room;
                    row.child(if mod_muted {
                        div()
                            .id("stage-mic-btn")
                            .cursor_not_allowed()
                            .flex()
                            .items_center()
                            .justify_center()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(semantic_rgb(semantic::DANGER_BG))
                            .border_1()
                            .border_color(semantic_rgb(semantic::DANGER_BORDER))
                            .text_color(semantic_rgb(semantic::DANGER_FG))
                            .opacity(0.85)
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .line_height(px(typography::LINE_HEIGHT_COMPACT))
                            .font_weight(FontWeight::BOLD)
                            .whitespace_nowrap()
                            .child("SERVER MUTED")
                            .into_any_element()
                    } else {
                        semantic_danger_toggle_button(
                            "stage-mic-btn",
                            if rtc.mic_muted { "Muted" } else { "Mic" },
                            rtc.mic_muted,
                        )
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.dispatch_rtc(RtcViewCommand::SetMicMuted(!rtc.mic_muted));
                        }))
                        .into_any_element()
                    })
                    .when(mod_muted, |r| {
                        r.child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .px(px(spacing::SPACE_1))
                                .py(px(2.0))
                                .bg(semantic_rgb(semantic::DANGER_BG))
                                .border_1()
                                .border_color(semantic_rgb(semantic::DANGER_BORDER))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(semantic_rgb(semantic::DANGER_FG))
                                .child("[MOD MUTED]"),
                        )
                    })
                    .when(rtc.mic_unavailable_warning.is_some(), |r| {
                        r.child(
                            div()
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .px(px(spacing::SPACE_1))
                                .py(px(2.0))
                                .bg(semantic_rgb(semantic::WARN_BG))
                                .border_1()
                                .border_color(semantic_rgb(semantic::WARN_BORDER))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(semantic_rgb(semantic::WARN_FG))
                                .child("[NO MIC]"),
                        )
                    })
                    .child(
                        semantic_danger_toggle_button(
                            "stage-deaf-btn",
                            if rtc.deafened { "Deaf" } else { "Deafen" },
                            rtc.deafened,
                        )
                        .on_click(cx.listener(move |this, _, _, _| {
                            this.dispatch_rtc(RtcViewCommand::SetDeafened(!rtc.deafened));
                        })),
                    )
                    .when(is_ptt && !mod_muted, |row| {
                        row.child(
                            mono_toggle_button(
                                "stage-ptt-hold-btn",
                                if rtc.ptt_pressed { "PTT · TX" } else { "PTT" },
                                rtc.ptt_pressed,
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetPttPressed(true));
                                }),
                            )
                            .on_mouse_up(
                                MouseButton::Left,
                                cx.listener(|this, _, _, _| {
                                    this.dispatch_rtc(RtcViewCommand::SetPttPressed(false));
                                }),
                            ),
                        )
                    })
                    .child(
                        mono_toggle_button(
                            "stage-share-btn",
                            if is_sharing { "Stop Share" } else { "Share" },
                            is_sharing,
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                if is_sharing {
                                    this.stop_screenshare(window, cx);
                                } else if is_connected {
                                    this.submit_screenshare_config(false, cx);
                                } else {
                                    this.open_encoder_rack(EncoderRackTab::Encoder, cx);
                                }
                            },
                        )),
                    )
                    .child(
                        div()
                            .w(px(borders::HAIRLINE_DIVIDER))
                            .h(px(spacing::SPACE_4))
                            .mx(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BORDER_SUBTLE)),
                    )
                })
                .when(is_sharing, |row| {
                    row.child(
                        mono_toggle_button(
                            "stage-share-audio-btn",
                            share_audio_toggle_label(rtc.local_screenshare_audio_active),
                            rtc.local_screenshare_audio_active,
                        )
                        .on_click(cx.listener(|this, _, _, _| {
                            this.toggle_local_screenshare_audio();
                        })),
                    )
                    .when(rtc.local_screenshare_audio_active, |row| {
                        row.child(
                            mono_toggle_button(
                                "stage-share-audio-apps-btn",
                                SharedString::from(share_audio_sources_button_label(
                                    &rtc.screenshare_audio_filter,
                                )),
                                shell.screenshare_audio_popover_open,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_screenshare_audio_popover(cx);
                            })),
                        )
                    })
                })
                .child(
                    mono_toggle_button("stage-encoder-rack-btn", "Screenshare", rack_enc_active)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if rack_enc_active {
                                this.close_encoder_rack(cx);
                            } else {
                                this.open_encoder_rack(EncoderRackTab::Encoder, cx);
                            }
                        })),
                )
                .child(
                    mono_toggle_button(
                        "stage-mixer-btn",
                        SharedString::from(format!("Mixer ({remote_participant_count})")),
                        rack_mix_active,
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if rack_mix_active {
                            this.close_encoder_rack(cx);
                        } else {
                            this.open_encoder_rack(EncoderRackTab::Mixer, cx);
                        }
                    })),
                )
                .child(
                    mono_toggle_button("stage-soundboard-btn", "Soundboard", rack_sb_active)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            if rack_sb_active {
                                this.close_encoder_rack(cx);
                            } else {
                                this.open_encoder_rack(EncoderRackTab::Soundboard, cx);
                            }
                        })),
                ),
        )
        .when(show_primary_call_controls, |bar| {
            bar.child(if is_active {
                semantic_danger_button("stage-disconnect-btn", "Disconnect", true)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.disconnect_call(window, cx);
                    }))
                    .into_any_element()
            } else {
                let can_join =
                    crate::layouts::shared::can_join_call_in_room(is_active, &join_room_for_bar)
                        && can_local_join_call_in_room(app_state, &rtc, &join_room_for_bar);
                mono_cta_button("stage-join-btn", "Join Call", can_join)
                    .when(can_join, |btn| {
                        btn.on_click(cx.listener(move |this, _, _, _| {
                            this.join_call_in_room(join_room_for_bar.clone());
                        }))
                    })
                    .into_any_element()
            })
        });

    let dual_share_live_strip = rtc
        .active_screenshare
        .as_ref()
        .filter(|s| s.config.dual_share.enabled)
        .map(|share| {
            let dual = &share.config.dual_share;
            let cur_layout = dual.layout;
            let cur_corner = cur_layout.pip_corner();
            let focus = dual.focus_mode;
            let is_composite = focus == UiDualShareFocusMode::Composite;
            let paused_chip = dual_share_paused_slot_warning_label(dual);

            div()
                .id("stage-dual-share-strip")
                .when(in_stage_fullscreen, |bar| {
                    bar.on_hover(cx.listener(|this, hovered: &bool, window, cx| {
                        this.set_fullscreen_chrome_hovered(
                            FullscreenChromeRegion::BottomBar,
                            *hovered,
                            window,
                            cx,
                        );
                    }))
                })
                .w_full()
                .flex_shrink_0()
                .px(px(spacing::SPACE_3))
                .py(px(spacing::SPACE_1))
                .bg(mono_rgb(palette::BG_BASE))
                .border_t_1()
                .border_color(mono_rgb(palette::BORDER_SUBTLE))
                .flex()
                .flex_wrap()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                .child("DUAL LAYOUT"),
                        )
                        .child(
                            mono_toggle_button(
                                "stage-dual-5050",
                                "[A|B]",
                                is_composite && cur_layout == UiDualShareLayout::SideBySide,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select_dual_share_layout(UiDualShareLayout::SideBySide, cx);
                            })),
                        )
                        .child(
                            mono_toggle_button(
                                "stage-dual-stack",
                                "[A/B]",
                                is_composite && cur_layout == UiDualShareLayout::TopBottom,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select_dual_share_layout(UiDualShareLayout::TopBottom, cx);
                            })),
                        )
                        .child(
                            mono_toggle_button(
                                "stage-dual-7030",
                                "[70/30]",
                                is_composite && cur_layout == UiDualShareLayout::FocusSide,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.select_dual_share_layout(UiDualShareLayout::FocusSide, cx);
                            })),
                        )
                        .child(
                            mono_toggle_button(
                                "stage-dual-pip",
                                "[PiP]",
                                is_composite && cur_layout.is_pip(),
                            )
                            .on_click(cx.listener(
                                move |this, _, _, cx| {
                                    this.select_dual_share_layout(
                                        UiDualShareLayout::PictureInPicture {
                                            corner: cur_corner,
                                            scale: UiPipScale::Medium,
                                        },
                                        cx,
                                    );
                                },
                            )),
                        )
                        .when(cur_layout.is_pip() && is_composite, |row| {
                            row.child(
                                mono_ghost_button(
                                    "stage-dual-pip-corner",
                                    SharedString::from(format!("[{}]", cur_corner.short_label())),
                                )
                                .on_click(cx.listener(
                                    move |this, _, _, cx| {
                                        this.select_dual_share_layout(
                                            UiDualShareLayout::PictureInPicture {
                                                corner: cur_corner.next(),
                                                scale: UiPipScale::Medium,
                                            },
                                            cx,
                                        );
                                    },
                                )),
                            )
                        })
                        .child(
                            div()
                                .w(px(borders::HAIRLINE_DIVIDER))
                                .h(px(spacing::SPACE_3))
                                .mx(px(2.0))
                                .bg(mono_rgb(palette::BORDER_SUBTLE)),
                        )
                        .child(
                            mono_toggle_button("stage-dual-swap", "[SWAP]", dual.swapped).on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.swap_dual_share_slots(cx);
                                }),
                            ),
                        )
                        .child(
                            mono_toggle_button(
                                "stage-dual-solo-a",
                                "[SOLO A]",
                                focus == UiDualShareFocusMode::SoloA,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_dual_share_solo(UiDualShareFocusMode::SoloA, cx);
                            })),
                        )
                        .child(
                            mono_toggle_button(
                                "stage-dual-solo-b",
                                "[SOLO B]",
                                focus == UiDualShareFocusMode::SoloB,
                            )
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.toggle_dual_share_solo(UiDualShareFocusMode::SoloB, cx);
                            })),
                        )
                        .child(
                            mono_ghost_button("stage-dual-replace-a", "[CHANGE A]").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.trigger_call_stage_replace_dual_slot(
                                        UiDualShareSlot::SlotA,
                                        cx,
                                    );
                                }),
                            ),
                        )
                        .child(
                            mono_ghost_button("stage-dual-replace-b", "[CHANGE B]").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.trigger_call_stage_replace_dual_slot(
                                        UiDualShareSlot::SlotB,
                                        cx,
                                    );
                                }),
                            ),
                        ),
                )
                .when_some(paused_chip, |row, chip_label| {
                    row.child(
                        div()
                            .id("stage-dual-paused-chip")
                            .flex_shrink_0()
                            .px(px(spacing::SPACE_2))
                            .py(px(1.0))
                            .bg(semantic_rgb(semantic::WARN_BG))
                            .border_1()
                            .border_color(semantic_rgb(semantic::WARN_BORDER))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_2XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(semantic_rgb(semantic::WARN_FG))
                            .child(chip_label),
                    )
                })
        });

    if in_stage_fullscreen {
        let show_overlay_row = (fs_chrome_visible && fullscreen_canvas_overlay_left.is_some())
            || fs_health_pill.is_some();
        return div()
            .relative()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(mono_rgb(palette::BG_VOID))
            .flex()
            .flex_col()
            // Full-bleed video/stage canvas stays fixed size while floating chrome hides/shows.
            .child(stage_canvas)
            // Floating top chrome stack (header + HUD + always-visible banners + multi-stream + canvas overlay / health pill).
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .right_0()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .when(fs_chrome_visible, |top| top.child(header_bar))
                    .when(fs_chrome_visible, |top| top.children(telemetry_strip))
                    .children(audio_warning_banner)
                    .children(mic_warning_banner)
                    .children(rtc_error_banner)
                    .when(fs_chrome_visible, |top| top.children(multi_stream_bar))
                    .when(show_overlay_row, |top| {
                        top.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .px(px(spacing::SPACE_2))
                                .pt(px(spacing::SPACE_2))
                                .flex()
                                .items_start()
                                .justify_between()
                                .gap(px(spacing::SPACE_2))
                                .when(fs_chrome_visible, |row| {
                                    row.children(fullscreen_canvas_overlay_left)
                                })
                                .when_some(fs_health_pill, |row, pill_kind| {
                                    row.child(
                                        div()
                                            .id("fullscreen-connection-health-pill-anchor")
                                            .flex_shrink_0()
                                            .ml_auto()
                                            .child(render_connection_health_pill(
                                                "fullscreen-connection-health-pill",
                                                pill_kind,
                                            )),
                                    )
                                }),
                        )
                    }),
            )
            // Floating bottom Call Control Strip + Dual-App layout strip (auto-hides with top chrome,
            // non-overlapping with the zoom HUD).
            .when(fs_chrome_visible, |col| {
                col.child(
                    div()
                        .absolute()
                        .bottom_0()
                        .left_0()
                        .right_0()
                        .flex()
                        .flex_col()
                        .children(dual_share_live_strip)
                        .child(bottom_control_bar),
                )
            })
            .into_any_element();
    }

    div()
        .flex_1()
        .w_full()
        .min_w_0()
        .min_h_0()
        .overflow_hidden()
        .bg(mono_rgb(palette::BG_VOID))
        .flex()
        .flex_col()
        // 1. Compact single-line Call Stage header
        .child(header_bar)
        // Expandable detailed Telemetry HUD strip (collapsed by default)
        .children(telemetry_strip)
        // Non-fatal screenshare audio capture warning banner
        .children(audio_warning_banner)
        // Non-fatal listen-only / dead-mic warning banner
        .children(mic_warning_banner)
        // Optional non-fatal RTC error strip
        .children(rtc_error_banner)
        // Optional multi-stream selector when >1 remote screenshares are active
        .children(multi_stream_bar)
        // 2. Full-bleed #000000 video canvas
        .child(stage_canvas)
        // Live Dual-App monochrome layout strip (outside canvas -> zero overlap with zoom HUD)
        .children(dual_share_live_strip)
        // 3. Bottom Call Control Strip (`44px` min-height wrapping single/multi-row Swiss control bar)
        .child(bottom_control_bar)
        .into_any_element()
}

/// Renders the compact mid-stream per-app audio-source popover accessible from `CallStage`
/// active screenshare controls. Toggling apps or switching modes dispatches
/// `UpdateScreenshareAudioFilter` immediately without restarting video.
pub fn render_screenshare_audio_filter_popover(
    shell: &RatrixShell,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    if !shell.screenshare_audio_popover_open {
        return None;
    }
    let rtc = shell.rtc_state();
    rtc.active_screenshare.as_ref()?;

    let selector = render_audio_app_filter_selector(
        "stage-aud-popover",
        &shell.encoder_rack_form.audio_filter_picker.filter,
        &rtc.audio_apps,
        RtcViewCommand::RefreshAudioApps,
        AudioFilterEditTarget::LiveImmediate,
        cx,
    );

    Some(
        div()
            .id("screenshare-audio-popover-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .bg(crate::style::modal_scrim_bg())
            .flex()
            .items_end()
            .justify_center()
            .pb(px(56.0))
            .px(px(spacing::SPACE_4))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_screenshare_audio_popover(cx);
                }),
            )
            .child(
                div()
                    .id("screenshare-audio-popover-panel")
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .w(px(440.0))
                    .max_w_full()
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .flex()
                    .flex_col()
                    .child(
                        div()
                            .px(px(spacing::SPACE_3))
                            .py(px(spacing::SPACE_2))
                            .bg(mono_rgb(palette::BG_BASE))
                            .border_b_1()
                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_XS))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                    .child("SCREENSHARE AUDIO SOURCES (LIVE)"),
                            )
                            .child(
                                mono_ghost_button("stage-aud-popover-close", "Close").on_click(
                                    cx.listener(|this, _, _, cx| {
                                        this.close_screenshare_audio_popover(cx);
                                    }),
                                ),
                            ),
                    )
                    .child(div().p(px(spacing::SPACE_3)).child(selector)),
            )
            .into_any_element(),
    )
}

/// Renders the root-level right-click monochrome context menu over the active remote screenshare.
pub fn render_remote_stream_context_menu(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let menu = shell.remote_stream_context_menu.clone()?;
    let participant = shell.rtc_state().participants.get(&menu.participant_id);
    let has_active_audio =
        participant.is_some_and(|p| p.has_screenshare_audio && p.screenshare_audio_subscribed);
    let stream_key = menu
        .track_id
        .as_ref()
        .map(|tid| (menu.participant_id.clone(), tid.clone()));
    let is_popped_out =
        stream_key.is_some() && shell.popped_out_stream_key.as_ref() == stream_key.as_ref();
    let in_fullscreen = shell.is_viewing_stage_fullscreen();
    let opts = resolve_remote_stream_context_menu_options(
        has_active_audio,
        is_popped_out,
        in_fullscreen,
        menu.track_id.is_some(),
    );

    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        menu.pos.0,
        menu.pos.1,
        REMOTE_STREAM_CONTEXT_MENU_WIDTH,
        remote_stream_context_menu_height(opts.show_audio_controls),
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    let audio_section: AnyElement = if let Some(p) =
        participant.filter(|p| p.has_screenshare_audio && p.screenshare_audio_subscribed)
    {
        render_participant_stream_control_row(
            "stage-remote-ctx",
            p,
            UiAudioStreamKind::ScreenshareAudio,
            false,
            shell.rtc_bridge(),
        )
    } else {
        div()
            .font_family(typography::FONT_TABULAR_MONO)
            .text_size(px(typography::TEXT_2XS))
            .text_color(mono_rgb(palette::TEXT_MUTED))
            .child("No screenshare audio track")
            .into_any_element()
    };

    let pid_pop = menu.participant_id.clone();
    let tid_pop = menu.track_id.clone();
    let name_pop = menu.display_name.clone();
    let pid_stop = menu.participant_id.clone();
    let tid_stop = menu.track_id.clone();

    Some(
        div()
            .id("stage-remote-ctx-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_remote_stream_context_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_remote_stream_context_menu(cx);
                }),
            )
            .child(
                div()
                    .id("stage-remote-ctx-menu")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(REMOTE_STREAM_CONTEXT_MENU_WIDTH))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .p(px(spacing::SPACE_2))
                    .flex()
                    .flex_col()
                    .gap(px(spacing::SPACE_2))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .truncate()
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .child(SharedString::from(format!(
                                "STREAM · {}",
                                menu.display_name
                            ))),
                    )
                    .child(mono_hairline_h())
                    .child(audio_section)
                    .child(mono_hairline_h())
                    .when(opts.can_stop_watching, |col| {
                        col.child(
                            div()
                                .id("stage-remote-ctx-popout")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .text_color(mono_rgb(palette::TEXT_PRIMARY))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.close_remote_stream_context_menu(cx);
                                    if is_popped_out {
                                        this.dock_back_remote_video(window, cx);
                                    } else if let Some(tid) = tid_pop.clone() {
                                        this.pop_out_remote_video(
                                            (pid_pop.clone(), tid),
                                            name_pop.clone(),
                                            window,
                                            cx,
                                        );
                                    }
                                }))
                                .child(opts.pop_out_label),
                        )
                    })
                    .child(
                        div()
                            .id("stage-remote-ctx-fullscreen")
                            .cursor_pointer()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.close_remote_stream_context_menu(cx);
                                this.toggle_stage_fullscreen(window, cx);
                            }))
                            .child(opts.fullscreen_label),
                    )
                    .when(opts.can_stop_watching, |col| {
                        col.child(
                            div()
                                .id("stage-remote-ctx-stop-watching")
                                .cursor_pointer()
                                .w_full()
                                .px(px(spacing::SPACE_2))
                                .py(px(spacing::SPACE_1))
                                .bg(mono_rgb(palette::BG_ELEVATED))
                                .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::PURE_WHITE))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    if let Some(tid) = tid_stop.clone() {
                                        this.set_remote_video_watching(
                                            pid_stop.clone(),
                                            tid,
                                            false,
                                            window,
                                            cx,
                                        );
                                    } else {
                                        this.close_remote_stream_context_menu(cx);
                                    }
                                }))
                                .child("Stop Watching"),
                        )
                    }),
            )
            .into_any_element(),
    )
}

/// Renders the root-level right-click monochrome context menu over the active local preview.
pub fn render_local_preview_context_menu(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let (raw_x, raw_y) = shell.local_preview.context_menu_pos?;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x,
        raw_y,
        PREVIEW_CONTEXT_MENU_WIDTH,
        PREVIEW_CONTEXT_MENU_HEIGHT,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    Some(
        div()
            .id("local-preview-ctx-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_local_preview_context_menu(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_local_preview_context_menu(cx);
                }),
            )
            .child(
                div()
                    .id("local-preview-ctx-menu")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(PREVIEW_CONTEXT_MENU_WIDTH))
                    .bg(mono_rgb(palette::BG_ELEVATED))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_STRONG))
                    .p(px(spacing::SPACE_1))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .id("local-preview-ctx-hide")
                            .cursor_pointer()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .font_weight(FontWeight::BOLD)
                            .text_color(mono_rgb(palette::PURE_WHITE))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.set_local_preview_watching(false, window, cx);
                            }))
                            .child("Hide Preview"),
                    )
                    .child(
                        div()
                            .id("local-preview-ctx-stop")
                            .cursor_pointer()
                            .w_full()
                            .px(px(spacing::SPACE_2))
                            .py(px(spacing::SPACE_1))
                            .bg(mono_rgb(palette::BG_ELEVATED))
                            .hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                            .font_family(typography::FONT_TABULAR_MONO)
                            .text_size(px(typography::TEXT_XS))
                            .text_color(mono_rgb(palette::TEXT_PRIMARY))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.stop_screenshare(window, cx);
                            }))
                            .child("Stop Share"),
                    ),
            )
            .into_any_element(),
    )
}

#[cfg(test)]
mod tests {
    use ratrix_core::LayoutMode;

    use super::{
        clamp_context_menu_position, collect_call_participants, format_stage_waiting_label,
        has_active_call_video, resolve_call_stage_presentation, CallStageOverride,
        CallStagePresentation,
    };
    use crate::rtc_bridge::{
        UiCallConnectionState, UiEncoderBackend, UiParticipantAudio, UiParticipantState,
        UiResolvedScreensharePlan, UiRtcState, UiScreenshareConfig,
    };

    #[test]
    fn context_menu_clamps_within_viewport_bounds() {
        assert_eq!(
            clamp_context_menu_position(300.0, 200.0, 188.0, 74.0, 1280.0, 800.0),
            (300.0, 200.0)
        );
        // Near bottom-right edge -> clamped cleanly inside margin.
        let (x, y) = clamp_context_menu_position(1260.0, 790.0, 188.0, 74.0, 1280.0, 800.0);
        assert_eq!(x, 1280.0 - 188.0 - 8.0);
        assert_eq!(y, 800.0 - 74.0 - 8.0);
        // Negative / near top-left -> clamped to margin.
        assert_eq!(
            clamp_context_menu_position(-10.0, 0.0, 188.0, 74.0, 1280.0, 800.0),
            (8.0, 8.0)
        );
    }

    #[test]
    fn call_stage_presentation_auto_collapses_and_distinguishes_audio_from_video() {
        // Idle / disconnected or viewing a different text room -> Hidden (even if Expanded).
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutA,
                false,
                true,
                false,
                CallStageOverride::Auto
            ),
            CallStagePresentation::Hidden
        );
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutA,
                false,
                true,
                false,
                CallStageOverride::Expanded
            ),
            CallStagePresentation::Hidden
        );
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutA,
                true,
                false,
                true,
                CallStageOverride::Expanded
            ),
            CallStagePresentation::Hidden
        );

        // Audio-only call in the call room -> CompactAudioBar.
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutA,
                true,
                true,
                false,
                CallStageOverride::Auto
            ),
            CallStagePresentation::CompactAudioBar
        );

        // Manual expand or active video/screenshare -> ExpandedVideoStage.
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutA,
                true,
                true,
                false,
                CallStageOverride::Expanded
            ),
            CallStagePresentation::ExpandedVideoStage
        );
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutA,
                true,
                true,
                true,
                CallStageOverride::Auto
            ),
            CallStagePresentation::ExpandedVideoStage
        );

        // Explicit Collapsed overrides active screenshare/video!
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutA,
                true,
                true,
                true,
                CallStageOverride::Collapsed
            ),
            CallStagePresentation::CompactAudioBar
        );
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutC,
                true,
                true,
                true,
                CallStageOverride::Collapsed
            ),
            CallStagePresentation::Hidden
        );

        // Layout B shows ExpandedVideoStage ONLY when call_active; idle returns Hidden.
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutB,
                false,
                false,
                false,
                CallStageOverride::Auto
            ),
            CallStagePresentation::Hidden
        );
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutB,
                true,
                false,
                false,
                CallStageOverride::Auto
            ),
            CallStagePresentation::ExpandedVideoStage
        );
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutC,
                true,
                true,
                false,
                CallStageOverride::Auto
            ),
            CallStagePresentation::Hidden
        );
        assert_eq!(
            resolve_call_stage_presentation(
                LayoutMode::LayoutC,
                true,
                true,
                true,
                CallStageOverride::Auto
            ),
            CallStagePresentation::ExpandedVideoStage
        );

        assert_eq!(
            format_stage_waiting_label(true, "Bob", true),
            "Ringing Bob..."
        );
        assert_eq!(
            format_stage_waiting_label(false, "general", true),
            "Waiting for peers to join or publish video"
        );
        assert_eq!(
            format_stage_waiting_label(true, "Bob", false),
            "Waiting for peers to join or publish video"
        );

        let mut rtc = UiRtcState::default();
        assert!(!has_active_call_video(&rtc, None, &[]));
        rtc.active_screenshare = Some(UiResolvedScreensharePlan {
            config: UiScreenshareConfig::default(),
            selected_encoder_backend: UiEncoderBackend::Software,
            selected_encoder_name: "SW".to_owned(),
            fallback_reason: None,
        });
        assert!(has_active_call_video(&rtc, None, &[]));
    }

    #[test]
    fn collect_call_participants_filters_room_and_deduplicates_local_user() {
        let mut rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            local_participant_id: Some("p-local".to_owned()),
            mic_muted: true,
            ..Default::default()
        };
        rtc.participants.insert(
            "p-local".to_owned(),
            UiParticipantState {
                participant_id: "p-local".to_owned(),
                user_id: "@alice:hs".to_owned(),
                device_id: "DEV1".to_owned(),
                display_name: "Alice".to_owned(),
                audio: UiParticipantAudio::default(),
                is_speaking: true,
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
        rtc.participants.insert(
            "p-bob".to_owned(),
            UiParticipantState {
                participant_id: "p-bob".to_owned(),
                user_id: "@bob:hs".to_owned(),
                device_id: "DEV2".to_owned(),
                display_name: "Bob".to_owned(),
                audio: UiParticipantAudio::default(),
                is_speaking: true,
                mic_muted_remotely: false,
                has_screenshare_video: true,
                screenshare_video_track_ids: vec!["TR_BOB_1".to_owned()],
                screenshare_video_subscribed: true,
                has_screenshare_audio: false,
                screenshare_audio_track_ids: Vec::new(),
                screenshare_audio_subscribed: false,
                e2ee_key_installed: true,
                testing_mic: false,
            },
        );

        // Non-matching room returns empty.
        assert!(
            collect_call_participants("!other:hs", &rtc, Some("@alice:hs"), "Alice", true)
                .is_empty()
        );

        // Matching room includes local once + remote Bob.
        let list = collect_call_participants("!voice:hs", &rtc, Some("@alice:hs"), "Alice", true);
        assert_eq!(list.len(), 2);
        assert!(list[0].is_local);
        assert_eq!(list[0].display_name, "Alice");
        assert!(list[0].is_muted);
        assert!(!list[0].is_speaking);
        assert!(!list[1].is_local);
        assert_eq!(list[1].display_name, "Bob");
        assert!(list[1].is_speaking);
        assert!(list[1].is_sharing_screen);
        assert!(!list[1].has_screenshare_audio);
        assert!(!list[0].testing_mic);
        assert!(!list[1].testing_mic);

        // testing_mic surfaces badge and suppresses speaking indicator for both local and remote.
        rtc.local_testing_mic = true;
        rtc.participants.get_mut("p-bob").unwrap().testing_mic = true;
        let testing_list =
            collect_call_participants("!voice:hs", &rtc, Some("@alice:hs"), "Alice", true);
        assert!(testing_list[0].testing_mic);
        assert!(!testing_list[0].is_speaking);
        assert!(testing_list[1].testing_mic);
        assert!(!testing_list[1].is_speaking);
    }

    #[test]
    fn live_mid_share_audio_toggle_generates_set_screenshare_audio_enabled_commands() {
        use super::{build_toggle_screenshare_audio_command, share_audio_toggle_label};
        use crate::rtc_bridge::RtcViewCommand;

        let mut rtc = UiRtcState::default();
        assert_eq!(build_toggle_screenshare_audio_command(&rtc), None);
        assert_eq!(
            share_audio_toggle_label(rtc.local_screenshare_audio_active),
            "[SHARE AUDIO: OFF]"
        );

        rtc.active_screenshare = Some(UiResolvedScreensharePlan {
            config: UiScreenshareConfig {
                include_system_audio: false,
                ..Default::default()
            },
            selected_encoder_backend: UiEncoderBackend::Software,
            selected_encoder_name: "SW".to_owned(),
            fallback_reason: None,
        });
        rtc.local_screenshare_audio_active = false;
        assert_eq!(
            build_toggle_screenshare_audio_command(&rtc),
            Some(RtcViewCommand::SetScreenshareAudioEnabled { enabled: true })
        );
        assert_eq!(
            share_audio_toggle_label(rtc.local_screenshare_audio_active),
            "[SHARE AUDIO: OFF]"
        );

        rtc.local_screenshare_audio_active = true;
        assert_eq!(
            build_toggle_screenshare_audio_command(&rtc),
            Some(RtcViewCommand::SetScreenshareAudioEnabled { enabled: false })
        );
        assert_eq!(
            share_audio_toggle_label(rtc.local_screenshare_audio_active),
            "[SHARE AUDIO: ON]"
        );
    }

    #[test]
    fn screenshare_audio_badge_visibility_requires_active_screenshare_and_audio() {
        use super::{
            format_stream_selector_label, should_show_local_screenshare_audio_badge,
            should_show_remote_screenshare_audio_badge, should_show_stage_header_audio_badge,
        };
        use crate::rtc_bridge::local_preview_stream_key;

        let mut rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            local_participant_id: Some("p-local".to_owned()),
            local_screenshare_audio_active: true,
            ..Default::default()
        };
        // Stale local_screenshare_audio_active without active_screenshare must NOT show badge.
        assert!(!should_show_local_screenshare_audio_badge(&rtc));

        rtc.active_screenshare = Some(UiResolvedScreensharePlan {
            config: UiScreenshareConfig::default(),
            selected_encoder_backend: UiEncoderBackend::Vaapi,
            selected_encoder_name: "VA-API".to_owned(),
            fallback_reason: None,
        });
        assert!(should_show_local_screenshare_audio_badge(&rtc));

        let local_key = local_preview_stream_key();
        assert!(should_show_stage_header_audio_badge(&rtc, Some(&local_key)));
        assert!(should_show_stage_header_audio_badge(&rtc, None));
        assert_eq!(
            format_stream_selector_label(&local_key, 0, &rtc),
            "Local Preview [AUDIO]"
        );

        rtc.local_screenshare_audio_active = false;
        assert!(!should_show_local_screenshare_audio_badge(&rtc));
        assert!(!should_show_stage_header_audio_badge(
            &rtc,
            Some(&local_key)
        ));
        assert_eq!(
            format_stream_selector_label(&local_key, 0, &rtc),
            "Local Preview"
        );

        let mut bob = UiParticipantState {
            participant_id: "p-bob".to_owned(),
            user_id: "@bob:hs".to_owned(),
            device_id: "DEV2".to_owned(),
            display_name: "Bob".to_owned(),
            audio: UiParticipantAudio::default(),
            is_speaking: false,
            mic_muted_remotely: false,
            has_screenshare_video: false,
            screenshare_video_track_ids: Vec::new(),
            screenshare_video_subscribed: false,
            has_screenshare_audio: true,
            screenshare_audio_track_ids: vec!["audio-track".to_owned()],
            screenshare_audio_subscribed: true,
            e2ee_key_installed: true,
            testing_mic: false,
        };
        // Remote audio without active screenshare video must NOT show badge.
        assert!(!should_show_remote_screenshare_audio_badge(&bob));

        bob.has_screenshare_video = true;
        bob.screenshare_video_track_ids = vec!["screen-track".to_owned()];
        bob.screenshare_video_subscribed = true;
        assert!(should_show_remote_screenshare_audio_badge(&bob));

        let remote_key = ("p-bob".to_owned(), "screen-track".to_owned());
        rtc.participants.insert("p-bob".to_owned(), bob);
        assert!(should_show_stage_header_audio_badge(
            &rtc,
            Some(&remote_key)
        ));
        assert_eq!(
            format_stream_selector_label(&remote_key, 1, &rtc),
            "Stream: Bob [AUDIO]"
        );

        let badges_on = collect_call_participants("!voice:hs", &rtc, None, "You", false);
        assert!(
            badges_on
                .iter()
                .find(|b| b.key == "p-bob")
                .unwrap()
                .has_screenshare_audio
        );

        // Remote toggles screenshare audio off -> badge clears immediately.
        rtc.participants
            .get_mut("p-bob")
            .unwrap()
            .has_screenshare_audio = false;
        assert!(!should_show_stage_header_audio_badge(
            &rtc,
            Some(&remote_key)
        ));
        assert_eq!(
            format_stream_selector_label(&remote_key, 1, &rtc),
            "Stream: Bob"
        );
        let badges_off = collect_call_participants("!voice:hs", &rtc, None, "You", false);
        assert!(
            !badges_off
                .iter()
                .find(|b| b.key == "p-bob")
                .unwrap()
                .has_screenshare_audio
        );
    }

    #[test]
    fn header_remote_stream_controls_deduplicate_when_canvas_overlay_is_present() {
        use super::should_show_header_remote_stream_controls;

        // Remote video with canvas overlay rendered (normal, narrow, fullscreen) -> hide header duplicates.
        assert!(!should_show_header_remote_stream_controls(
            true, false, true
        ));
        // Remote video without canvas overlay (e.g. same-user second device) -> keep header fallback.
        assert!(should_show_header_remote_stream_controls(
            true, false, false
        ));
        // Local preview -> keep header controls.
        assert!(should_show_header_remote_stream_controls(true, true, false));
        assert!(should_show_header_remote_stream_controls(true, true, true));
        // No active video -> keep header controls.
        assert!(should_show_header_remote_stream_controls(
            false, false, false
        ));
    }

    #[test]
    fn screenshare_audio_warning_displays_dismisses_and_autoclears() {
        use super::{
            should_show_generic_rtc_error, ScreenshareAudioWarningState,
            SCREENSHARE_AUDIO_DEGRADED_SCOPE, SCREENSHARE_AUDIO_ERROR_SCOPE,
        };

        let mut warn = ScreenshareAudioWarningState::default();
        assert_eq!(warn.active_message(), None);
        assert!(!warn.is_active_degraded());

        // Unrelated scopes are ignored.
        assert!(!warn.on_rtc_error("voice_input_mode", "bad threshold"));
        assert_eq!(warn.active_message(), None);

        // Non-fatal screenshare_audio warning surfaces and deduplicates generic rtc.last_error.
        assert!(warn.on_rtc_error(SCREENSHARE_AUDIO_ERROR_SCOPE, "PipeWire loopback denied"));
        assert_eq!(warn.active_message(), Some("PipeWire loopback denied"));
        assert!(!warn.is_active_degraded());
        assert_eq!(
            should_show_generic_rtc_error(Some("PipeWire loopback denied"), warn.active_message()),
            None
        );
        assert_eq!(
            should_show_generic_rtc_error(Some("Other RTC failure"), warn.active_message()),
            Some("Other RTC failure")
        );

        // Manual dismiss clears warning immediately.
        assert!(warn.dismiss());
        assert_eq!(warn.active_message(), None);
        assert!(!warn.dismiss());

        // Failed-to-start warning stays visible while sharing video-only, then auto-clears on audio active.
        assert!(warn.on_rtc_error(SCREENSHARE_AUDIO_ERROR_SCOPE, "Loopback unavailable"));
        let mut rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_screenshare: Some(UiResolvedScreensharePlan {
                config: UiScreenshareConfig {
                    include_system_audio: false,
                    ..Default::default()
                },
                selected_encoder_backend: UiEncoderBackend::Software,
                selected_encoder_name: "SW".to_owned(),
                fallback_reason: None,
            }),
            local_screenshare_audio_active: false,
            ..Default::default()
        };
        assert!(!warn.sync_with_rtc_state(&rtc));
        assert_eq!(warn.active_message(), Some("Loopback unavailable"));

        rtc.local_screenshare_audio_active = true;
        assert!(warn.sync_with_rtc_state(&rtc));
        assert_eq!(warn.active_message(), None);

        // Degraded-active Windows < 20348 loopback banner stays visible while audio IS active.
        let win_msg = "Windows 10 build < 20348 detected: using full system audio loopback — call voices may echo.";
        assert!(warn.on_rtc_error(SCREENSHARE_AUDIO_DEGRADED_SCOPE, win_msg));
        assert_eq!(warn.active_message(), Some(win_msg));
        assert!(warn.is_active_degraded());
        assert!(
            !warn.sync_with_rtc_state(&rtc),
            "degraded loopback banner must persist while local_screenshare_audio_active == true"
        );
        assert_eq!(warn.active_message(), Some(win_msg));

        // Clears on manual dismiss.
        assert!(warn.dismiss());
        assert_eq!(warn.active_message(), None);
        assert!(!warn.is_active_degraded());

        // Clears when local screenshare audio is toggled off.
        assert!(warn.on_rtc_error(SCREENSHARE_AUDIO_DEGRADED_SCOPE, win_msg));
        rtc.local_screenshare_audio_active = false;
        assert!(warn.sync_with_rtc_state(&rtc));
        assert_eq!(warn.active_message(), None);

        // Clears on StopScreenshare.
        rtc.local_screenshare_audio_active = true;
        assert!(warn.on_rtc_error(SCREENSHARE_AUDIO_DEGRADED_SCOPE, win_msg));
        rtc.active_screenshare = None;
        assert!(warn.sync_with_rtc_state(&rtc));
        assert_eq!(warn.active_message(), None);

        // Clears on LeaveCall (connection Idle).
        rtc.active_screenshare = Some(UiResolvedScreensharePlan {
            config: UiScreenshareConfig {
                include_system_audio: true,
                ..Default::default()
            },
            selected_encoder_backend: UiEncoderBackend::Software,
            selected_encoder_name: "SW".to_owned(),
            fallback_reason: None,
        });
        assert!(warn.on_rtc_error(SCREENSHARE_AUDIO_DEGRADED_SCOPE, win_msg));
        rtc.connection = UiCallConnectionState::Idle;
        assert!(warn.sync_with_rtc_state(&rtc));
        assert_eq!(warn.active_message(), None);

        // Auto-clears failed-to-start warning on StopScreenshare and LeaveCall as before.
        rtc.connection = UiCallConnectionState::Connected;
        rtc.local_screenshare_audio_active = false;
        assert!(warn.on_rtc_error(SCREENSHARE_AUDIO_ERROR_SCOPE, "Loopback unavailable"));
        rtc.active_screenshare = None;
        assert!(warn.sync_with_rtc_state(&rtc));
        assert_eq!(warn.active_message(), None);

        assert!(warn.on_rtc_error(SCREENSHARE_AUDIO_ERROR_SCOPE, "Loopback unavailable"));
        rtc.connection = UiCallConnectionState::Idle;
        assert!(warn.sync_with_rtc_state(&rtc));
        assert_eq!(warn.active_message(), None);
    }

    #[test]
    fn remote_video_watch_action_and_audio_badge_survive_stop_watching() {
        use super::{
            has_active_call_video, resolve_remote_video_watch_action,
            should_show_remote_screenshare_audio_badge, RemoteVideoWatchAction,
        };

        // Not sharing -> no watch control, no audio badge.
        assert_eq!(
            resolve_remote_video_watch_action(None, false),
            RemoteVideoWatchAction::None
        );
        assert_eq!(
            resolve_remote_video_watch_action(Some(""), true),
            RemoteVideoWatchAction::None
        );

        let mut bob = UiParticipantState {
            participant_id: "p-bob".to_owned(),
            user_id: "@bob:hs".to_owned(),
            device_id: "DEV2".to_owned(),
            display_name: "Bob".to_owned(),
            audio: UiParticipantAudio::default(),
            is_speaking: false,
            mic_muted_remotely: false,
            has_screenshare_video: true,
            screenshare_video_track_ids: vec!["TR_VID_1".to_owned()],
            screenshare_video_subscribed: true,
            has_screenshare_audio: true,
            screenshare_audio_track_ids: vec!["TR_SAUD_1".to_owned()],
            screenshare_audio_subscribed: true,
            e2ee_key_installed: true,
            testing_mic: false,
        };
        let mut rtc = UiRtcState::default();
        rtc.participants.insert("p-bob".to_owned(), bob.clone());

        assert_eq!(
            resolve_remote_video_watch_action(
                bob.published_video_track_id(),
                bob.is_watching_screenshare_video()
            ),
            RemoteVideoWatchAction::Watching {
                track_id: "TR_VID_1".to_owned(),
            }
        );
        assert!(has_active_call_video(&rtc, None, &[]));
        assert!(should_show_remote_screenshare_audio_badge(&bob));

        // After Stop Watching: watch button switches to Stopped (Watch Stream),
        // `has_active_call_video` ignores the unsubscribed share, and active [AUDIO] badge hides
        // because Stop Watching unsubscribes both video and ScreenShareAudio.
        bob.screenshare_video_subscribed = false;
        bob.screenshare_audio_subscribed = false;
        rtc.participants.insert("p-bob".to_owned(), bob.clone());
        assert_eq!(
            resolve_remote_video_watch_action(
                bob.published_video_track_id(),
                bob.is_watching_screenshare_video()
            ),
            RemoteVideoWatchAction::Stopped {
                track_id: "TR_VID_1".to_owned(),
            }
        );
        assert!(!has_active_call_video(&rtc, None, &[]));
        assert!(!should_show_remote_screenshare_audio_badge(&bob));
    }

    #[test]
    fn remote_stream_context_menu_options_and_clamping() {
        use super::{
            clamp_context_menu_position, remote_stream_context_menu_height,
            resolve_remote_stream_context_menu_options, REMOTE_STREAM_CONTEXT_MENU_WIDTH,
        };

        let opts_windowed = resolve_remote_stream_context_menu_options(true, false, false, true);
        assert!(opts_windowed.show_audio_controls);
        assert_eq!(opts_windowed.pop_out_label, "Pop Out");
        assert_eq!(opts_windowed.fullscreen_label, "Enter Fullscreen");
        assert!(opts_windowed.can_stop_watching);

        let opts_fs_popped = resolve_remote_stream_context_menu_options(false, true, true, true);
        assert!(!opts_fs_popped.show_audio_controls);
        assert_eq!(opts_fs_popped.pop_out_label, "Dock Back");
        assert_eq!(opts_fs_popped.fullscreen_label, "Exit Fullscreen");
        assert!(opts_fs_popped.can_stop_watching);

        let (x, y) = clamp_context_menu_position(
            1270.0,
            790.0,
            REMOTE_STREAM_CONTEXT_MENU_WIDTH,
            remote_stream_context_menu_height(true),
            1280.0,
            800.0,
        );
        assert!(x + REMOTE_STREAM_CONTEXT_MENU_WIDTH <= 1280.0);
        assert!(y + remote_stream_context_menu_height(true) <= 800.0);
    }

    #[test]
    fn call_rejoin_gating_respects_blocked_rooms_and_snapshot_power_levels() {
        use std::sync::Arc;

        use ratrix_core::{AppState, RoomMembersSnapshot, PRIVILEGED_CREATOR_POWER_LEVEL};

        use super::can_local_join_call_in_room;

        let mut app = AppState::empty_logged_out();
        let mut rtc = UiRtcState::default();
        assert!(can_local_join_call_in_room(&app, &rtc, "!room:hs"));

        // Blocked by rtc_state enforcement.
        rtc.call_join_blocked_rooms.insert("!room:hs".to_owned());
        assert!(!can_local_join_call_in_room(&app, &rtc, "!room:hs"));

        // Cleared in rtc_state, but RoomMembersSnapshot shows PL < call.member -> still gated.
        rtc.call_join_blocked_rooms.clear();
        Arc::make_mut(&mut app.room_members).insert(
            "!room:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                local_power_level: -1,
                call_member_level: 0,
                call_member_explicit: true,
                ..Default::default()
            }),
        );
        assert!(!can_local_join_call_in_room(&app, &rtc, "!room:hs"));

        // PL restored >= call.member -> allowed again.
        Arc::make_mut(&mut app.room_members).insert(
            "!room:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                local_power_level: 0,
                call_member_level: 0,
                call_member_explicit: true,
                ..Default::default()
            }),
        );
        assert!(can_local_join_call_in_room(&app, &rtc, "!room:hs"));

        // Room v12+ creator is always permitted.
        Arc::make_mut(&mut app.room_members).insert(
            "!room:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                local_power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
                call_member_level: 100,
                call_member_explicit: true,
                ..Default::default()
            }),
        );
        assert!(can_local_join_call_in_room(&app, &rtc, "!room:hs"));
    }

    #[test]
    fn room_call_participants_cache_hits_on_unchanged_revision_and_invalidates_immediately() {
        use std::sync::Arc;

        use ratrix_core::{state::ActiveCallMember, AppState, AuthState, SessionMeta};

        use super::RoomCallParticipantsCache;
        use crate::rtc_bridge::{UiCallConnectionState, UiParticipantAudio, UiParticipantState};

        let mut cache = RoomCallParticipantsCache::new();
        let mut app = AppState::empty_logged_out();
        app.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@me:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEVME".to_owned(),
            cross_signing_ready: true,
        });
        app.active_call_members.insert(
            "!voice:hs".to_owned(),
            vec![ActiveCallMember {
                user_id: "@alice:hs".to_owned(),
                device_id: "DEVA".to_owned(),
                display_name: Some("Alice".to_owned()),
                avatar_url: None,
                created_ts_ms: 10_000,
                expires_ms: 60_000,
            }],
        );

        let app_arc = Arc::new(app.clone());
        let rtc_arc = Arc::new(UiRtcState::default());

        // Empty room hits the zero-allocation fast path without missing.
        let empty = cache.get_or_compute_for_arc("!quiet:hs", &app_arc, &rtc_arc, false, 15_000);
        assert!(empty.is_empty());
        assert_eq!(cache.misses(), 0);
        assert_eq!(cache.hits(), 1);

        // Active room computes once, then subsequent 60 Hz reads hit cache with same Arc.
        let first = cache.get_or_compute_for_arc("!voice:hs", &app_arc, &rtc_arc, false, 15_000);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].display_name, "Alice");
        assert_eq!(cache.misses(), 1);
        let rev1 = cache.revision();

        let second = cache.get_or_compute_for_arc("!voice:hs", &app_arc, &rtc_arc, false, 15_016);
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(cache.misses(), 1);
        assert_eq!(cache.revision(), rev1);

        // Adding a live SFU participant immediately invalidates and increments revision.
        let mut rtc_joined = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            ..Default::default()
        };
        rtc_joined.participants.insert(
            "@bob:hs".to_owned(),
            UiParticipantState {
                participant_id: "@bob:hs".to_owned(),
                user_id: "@bob:hs".to_owned(),
                device_id: "DEVB".to_owned(),
                display_name: "Bob".to_owned(),
                audio: UiParticipantAudio::default(),
                is_speaking: true,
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
        let rtc_joined_arc = Arc::new(rtc_joined);
        let third =
            cache.get_or_compute_for_arc("!voice:hs", &app_arc, &rtc_joined_arc, false, 15_032);
        assert!(cache.revision() > rev1);
        assert_eq!(cache.misses(), 2);
        // Local user + Bob (SFU) + Alice (signaling) = 3 participants.
        assert_eq!(third.len(), 3);

        // Toggling local_speaking invalidates immediately.
        let rev_before_speak = cache.revision();
        let fourth =
            cache.get_or_compute_for_arc("!voice:hs", &app_arc, &rtc_joined_arc, true, 15_048);
        assert!(cache.revision() > rev_before_speak);
        assert!(fourth.iter().any(|p| p.is_local && p.is_speaking));
    }

    #[test]
    fn server_muted_badge_projection_and_fingerprint_invalidation() {
        use std::sync::Arc;

        use ratrix_core::{
            AppState, AuthState, RoomMemberItem, RoomMemberMembership, RoomMemberRole,
            RoomMembersSnapshot, SessionMeta,
        };

        use super::RoomCallParticipantsCache;
        use crate::rtc_bridge::{UiCallConnectionState, UiParticipantAudio, UiParticipantState};

        let mut cache = RoomCallParticipantsCache::new();
        let mut app = AppState::empty_logged_out();
        app.auth = AuthState::LoggedIn(SessionMeta {
            user_id: "@me:hs".to_owned(),
            homeserver_url: "https://hs".to_owned(),
            device_id: "DEVME".to_owned(),
            cross_signing_ready: true,
        });
        Arc::make_mut(&mut app.room_members).insert(
            "!voice:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![RoomMemberItem {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: 0,
                    role: RoomMemberRole::Member,
                }],
                events_default: 0,
                users_default: 0,
                call_member_level: 0,
                call_member_explicit: true,
                ..Default::default()
            }),
        );

        let mut rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            ..Default::default()
        };
        rtc.participants.insert(
            "@bob:hs".to_owned(),
            UiParticipantState {
                participant_id: "@bob:hs".to_owned(),
                user_id: "@bob:hs".to_owned(),
                device_id: "DEVB".to_owned(),
                display_name: "Bob".to_owned(),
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

        let app_arc = Arc::new(app.clone());
        let rtc_arc = Arc::new(rtc.clone());
        let badges0 = cache.get_or_compute_for_arc("!voice:hs", &app_arc, &rtc_arc, false, 10_000);
        assert!(badges0.iter().all(|b| !b.is_server_muted));
        let rev0 = cache.revision();

        // Server-muting local user via `mic_force_muted_by_room` invalidates fingerprint & sets badge.
        let mut rtc_local_mod_muted = rtc.clone();
        rtc_local_mod_muted.mic_force_muted_by_room = true;
        let rtc_local_arc = Arc::new(rtc_local_mod_muted);
        let badges1 =
            cache.get_or_compute_for_arc("!voice:hs", &app_arc, &rtc_local_arc, false, 10_016);
        assert!(cache.revision() > rev0);
        assert!(badges1.iter().any(|b| b.is_local && b.is_server_muted));
        assert!(badges1.iter().any(|b| !b.is_local && !b.is_server_muted));
        let rev1 = cache.revision();

        // Server-muting remote peer via RoomMembersSnapshot PL drop invalidates fingerprint & sets badge.
        let mut app_bob_muted = app;
        Arc::make_mut(&mut app_bob_muted.room_members).insert(
            "!voice:hs".to_owned(),
            Arc::new(RoomMembersSnapshot {
                members: vec![RoomMemberItem {
                    user_id: "@bob:hs".to_owned(),
                    display_name: "Bob".to_owned(),
                    avatar_url: None,
                    membership: RoomMemberMembership::Joined,
                    power_level: -1,
                    role: RoomMemberRole::Member,
                }],
                events_default: 0,
                users_default: 0,
                call_member_level: 0,
                call_member_explicit: true,
                ..Default::default()
            }),
        );
        let app_bob_arc = Arc::new(app_bob_muted);
        let badges2 =
            cache.get_or_compute_for_arc("!voice:hs", &app_bob_arc, &rtc_arc, false, 10_032);
        assert!(cache.revision() > rev1);
        assert!(badges2.iter().any(|b| b.is_local && !b.is_server_muted));
        assert!(badges2
            .iter()
            .any(|b| b.user_id.as_deref() == Some("@bob:hs") && b.is_server_muted));
    }

    #[test]
    fn livekit_participant_disconnected_suppresses_stale_call_member_and_unsuppresses_on_newer_or_rejoin(
    ) {
        use std::sync::Arc;

        use super::{
            collect_room_call_participants, effective_room_call_count, RoomCallParticipantsCache,
        };
        use crate::rtc_bridge::UiParticipantAudio;

        let now_ms = 200_000;
        let mut app = ratrix_core::AppState::empty_logged_out();
        app.auth = ratrix_core::AuthState::LoggedIn(ratrix_core::SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@alice:hs".to_owned(),
            device_id: "ADEV".to_owned(),
            cross_signing_ready: true,
        });
        app.active_call_members.insert(
            "!voice:hs".to_owned(),
            vec![
                ratrix_core::state::ActiveCallMember {
                    user_id: "@alice:hs".to_owned(),
                    device_id: "ADEV".to_owned(),
                    created_ts_ms: 100_000,
                    expires_ms: 1_800_000,
                    display_name: Some("Alice".to_owned()),
                    avatar_url: None,
                },
                ratrix_core::state::ActiveCallMember {
                    user_id: "@bob:hs".to_owned(),
                    device_id: "BDEV".to_owned(),
                    created_ts_ms: 150_000,
                    expires_ms: 1_800_000,
                    display_name: Some("Bob".to_owned()),
                    avatar_url: None,
                },
            ],
        );

        let mut rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            local_participant_id: Some("@alice:hs:ADEV".to_owned()),
            ..Default::default()
        };

        // Before LiveKit departure: Bob appears as a signaling-only participant (count = 2).
        let before = collect_room_call_participants("!voice:hs", &app, &rtc, false, now_ms);
        assert_eq!(before.len(), 2);
        assert_eq!(
            effective_room_call_count("!voice:hs", &app, &rtc, now_ms),
            2
        );

        // LiveKit emits ParticipantDisconnected for Bob at 180_000 (>= Bob's origin_server_ts 150_000).
        // Stale signaling-only entry vanishes immediately from both badges and count!
        rtc.remote_departed_at_ms
            .insert("@bob:hs".to_owned(), 180_000);
        let suppressed = collect_room_call_participants("!voice:hs", &app, &rtc, false, now_ms);
        assert_eq!(suppressed.len(), 1);
        assert!(suppressed
            .iter()
            .all(|b| b.user_id.as_deref() != Some("@bob:hs")));
        assert_eq!(
            effective_room_call_count("!voice:hs", &app, &rtc, now_ms),
            1
        );

        // Cache invalidates when `remote_departed_at_ms` changes.
        let mut cache = RoomCallParticipantsCache::new();
        let app_arc = Arc::new(app.clone());
        let rtc_suppressed_arc = Arc::new(rtc.clone());
        let cached_suppressed =
            cache.get_or_compute_for_arc("!voice:hs", &app_arc, &rtc_suppressed_arc, false, now_ms);
        assert_eq!(cached_suppressed.len(), 1);
        let rev_suppressed = cache.revision();

        // Bob publishes a NEWER call.member with `origin_server_ts > 180_000` -> un-suppressed!
        let mut app_newer = app.clone();
        app_newer
            .active_call_members
            .get_mut("!voice:hs")
            .unwrap()
            .push(ratrix_core::state::ActiveCallMember {
                user_id: "@bob:hs".to_owned(),
                device_id: "BDEV2".to_owned(),
                created_ts_ms: 185_000,
                expires_ms: 1_800_000,
                display_name: Some("Bob".to_owned()),
                avatar_url: None,
            });
        let unsuppressed_newer =
            collect_room_call_participants("!voice:hs", &app_newer, &rtc, false, now_ms);
        assert_eq!(unsuppressed_newer.len(), 2);
        assert!(unsuppressed_newer
            .iter()
            .any(|b| b.user_id.as_deref() == Some("@bob:hs")));
        assert_eq!(
            effective_room_call_count("!voice:hs", &app_newer, &rtc, now_ms),
            2
        );

        // Alternatively, Bob reconnects to LiveKit -> departure cleared & SFU badge shown immediately.
        let mut rtc_rejoined = rtc.clone();
        rtc_rejoined.remote_departed_at_ms.remove("@bob:hs");
        rtc_rejoined.participants.insert(
            "@bob:hs:BDEV".to_owned(),
            UiParticipantState {
                participant_id: "@bob:hs:BDEV".to_owned(),
                user_id: "@bob:hs".to_owned(),
                device_id: "BDEV".to_owned(),
                display_name: "Bob".to_owned(),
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
        let rtc_rejoined_arc = Arc::new(rtc_rejoined);
        let cached_rejoined =
            cache.get_or_compute_for_arc("!voice:hs", &app_arc, &rtc_rejoined_arc, false, now_ms);
        assert!(cache.revision() > rev_suppressed);
        assert_eq!(cached_rejoined.len(), 2);
        assert!(cached_rejoined
            .iter()
            .any(|b| b.user_id.as_deref() == Some("@bob:hs") && b.is_sfu_connected));
    }

    #[test]
    fn mid_stream_audio_filter_popover_labels_and_command_generation() {
        use crate::rtc_bridge::{
            RtcViewCommand, UiEncoderBackend, UiResolvedScreensharePlan, UiScreenshareAudioFilter,
            UiScreenshareAudioFilterMode,
        };
        use crate::views::call_stage::{
            build_mid_stream_audio_filter_command, share_audio_sources_button_label,
        };

        // Inactive share yields None (no live filter command emitted when not sharing).
        let mut rtc = UiRtcState::default();
        let excl = UiScreenshareAudioFilter {
            mode: UiScreenshareAudioFilterMode::ExcludeApps,
            app_ids: vec!["discord".to_owned(), "ratrix".to_owned()],
        };
        assert_eq!(build_mid_stream_audio_filter_command(&rtc, &excl), None);
        assert_eq!(
            share_audio_sources_button_label(&UiScreenshareAudioFilter::default()),
            "[APPS: ALL APPS]"
        );

        // Active share emits sanitized UpdateScreenshareAudioFilter without touching video.
        rtc.active_screenshare = Some(UiResolvedScreensharePlan {
            config: UiScreenshareConfig::default(),
            selected_encoder_backend: UiEncoderBackend::Software,
            selected_encoder_name: "Software".to_owned(),
            fallback_reason: None,
        });
        rtc.local_screenshare_audio_active = true;

        let cmd = build_mid_stream_audio_filter_command(&rtc, &excl).expect("command emitted");
        assert_eq!(
            cmd,
            RtcViewCommand::UpdateScreenshareAudioFilter(UiScreenshareAudioFilter {
                mode: UiScreenshareAudioFilterMode::ExcludeApps,
                app_ids: vec!["discord".to_owned()],
            })
        );
        assert_eq!(
            share_audio_sources_button_label(&excl.sanitized()),
            "[APPS: ALL -1]"
        );

        let incl = UiScreenshareAudioFilter {
            mode: UiScreenshareAudioFilterMode::IncludeApps,
            app_ids: vec!["Firefox".to_owned(), "Spotify".to_owned()],
        };
        assert_eq!(
            share_audio_sources_button_label(&incl.sanitized()),
            "[APPS: ONLY 2]"
        );
        assert_eq!(
            build_mid_stream_audio_filter_command(&rtc, &incl),
            Some(RtcViewCommand::UpdateScreenshareAudioFilter(
                UiScreenshareAudioFilter {
                    mode: UiScreenshareAudioFilterMode::IncludeApps,
                    app_ids: vec!["firefox".to_owned(), "spotify".to_owned()],
                }
            ))
        );
    }

    #[test]
    fn call_stage_dual_share_live_strip_controls_paused_warning_and_clean_reset() {
        use crate::rtc_bridge::{
            RtcViewCommand, UiDualShareConfig, UiDualShareFocusMode, UiDualShareLayout,
            UiDualShareSlot, UiDualShareSlotStatus, UiEncoderBackend, UiPipCorner, UiPipScale,
            UiResolvedScreensharePlan, UiScreenshareConfig,
        };
        use crate::views::call_stage::{
            build_dual_share_layout_command, build_dual_share_replace_slot_command,
            build_dual_share_solo_toggle_command, build_dual_share_swap_command,
            dual_share_paused_slot_warning_label, should_show_dual_share_live_strip,
        };

        // Inactive or single-source share hides dual strip and emits no dual commands.
        let mut rtc = UiRtcState::default();
        assert!(!should_show_dual_share_live_strip(&rtc));
        assert_eq!(
            build_dual_share_layout_command(&rtc, UiDualShareLayout::TopBottom),
            None
        );
        assert_eq!(build_dual_share_swap_command(&rtc), None);

        rtc.active_screenshare = Some(UiResolvedScreensharePlan {
            config: UiScreenshareConfig {
                dual_share: UiDualShareConfig {
                    enabled: true,
                    layout: UiDualShareLayout::SideBySide,
                    focus_mode: UiDualShareFocusMode::Composite,
                    swapped: false,
                    slot_a_status: UiDualShareSlotStatus::Active,
                    slot_b_status: UiDualShareSlotStatus::Active,
                    ..Default::default()
                },
                ..Default::default()
            },
            selected_encoder_backend: UiEncoderBackend::Software,
            selected_encoder_name: "Software".to_owned(),
            fallback_reason: None,
        });
        assert!(should_show_dual_share_live_strip(&rtc));
        assert_eq!(
            dual_share_paused_slot_warning_label(
                &rtc.active_screenshare.as_ref().unwrap().config.dual_share
            ),
            None
        );

        let pip = UiDualShareLayout::PictureInPicture {
            corner: UiPipCorner::TopRight,
            scale: UiPipScale::Medium,
        };
        assert_eq!(
            build_dual_share_layout_command(&rtc, pip),
            Some(RtcViewCommand::UpdateDualShareLayout(pip))
        );
        assert_eq!(
            build_dual_share_swap_command(&rtc),
            Some(RtcViewCommand::SwapDualShareSlots)
        );
        assert_eq!(
            build_dual_share_solo_toggle_command(&rtc, UiDualShareFocusMode::SoloA),
            Some(RtcViewCommand::SetDualShareSolo(
                UiDualShareFocusMode::SoloA
            ))
        );
        // Clicking SoloA while already SoloA toggles back to Composite.
        rtc.active_screenshare
            .as_mut()
            .unwrap()
            .config
            .dual_share
            .focus_mode = UiDualShareFocusMode::SoloA;
        assert_eq!(
            build_dual_share_solo_toggle_command(&rtc, UiDualShareFocusMode::SoloA),
            Some(RtcViewCommand::SetDualShareSolo(
                UiDualShareFocusMode::Composite
            ))
        );
        assert_eq!(
            build_dual_share_replace_slot_command(&rtc, UiDualShareSlot::SlotB, None, None),
            Some(RtcViewCommand::ReplaceDualShareSlot {
                slot: UiDualShareSlot::SlotB,
                target_id: None,
                label: None,
            })
        );

        // Waiting and Active slots (including static unchanged windows) never show a paused chip.
        {
            let dual = &mut rtc.active_screenshare.as_mut().unwrap().config.dual_share;
            dual.slot_a_status = UiDualShareSlotStatus::Active;
            dual.slot_b_status = UiDualShareSlotStatus::Waiting;
            assert_eq!(dual_share_paused_slot_warning_label(dual), None);
            dual.slot_b_status = UiDualShareSlotStatus::Active;
            assert_eq!(dual_share_paused_slot_warning_label(dual), None);
        }

        // Disconnected/closed slot warning chip labels.
        rtc.active_screenshare
            .as_mut()
            .unwrap()
            .config
            .dual_share
            .slot_b_status = UiDualShareSlotStatus::PausedMinimized;
        assert_eq!(
            dual_share_paused_slot_warning_label(
                &rtc.active_screenshare.as_ref().unwrap().config.dual_share
            ),
            Some("[APP B PAUSED]")
        );
        rtc.active_screenshare
            .as_mut()
            .unwrap()
            .config
            .dual_share
            .slot_a_status = UiDualShareSlotStatus::PausedMinimized;
        assert_eq!(
            dual_share_paused_slot_warning_label(
                &rtc.active_screenshare.as_ref().unwrap().config.dual_share
            ),
            Some("[APPS A & B PAUSED]")
        );

        // Clean reset on StopScreenshare / LeaveCall clears active_screenshare -> strip hides.
        rtc.active_screenshare = None;
        assert!(!should_show_dual_share_live_strip(&rtc));
    }
}
