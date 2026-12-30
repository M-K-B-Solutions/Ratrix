//! Per-User & Per-Stream Volume Mixer Popover and shared monochrome stream controls (`SPEC.md` §4.4).

use gpui::{
    div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, MouseDownEvent,
    MouseMoveEvent, SharedString, Window,
};
use ratrix_core::{AppState, CallPowerLevelModerationAction, CoreCommand, RoomMembersSnapshot};
use ratrix_theme::{palette, semantic, spacing, typography};

use crate::{
    layouts::shared::render_avatar_or_monogram,
    rtc_bridge::{
        RtcViewBridge, RtcViewCommand, UiAudioStreamKind, UiParticipantState, UiRtcState,
        MAX_PARTICIPANT_VOL, MIN_PARTICIPANT_VOL,
    },
    shell::RatrixShell,
    style::{
        mono_ghost_button, mono_hairline_h, mono_inline_audio_badge, mono_rgb,
        mono_screenshare_audio_badge, mono_toggle_button, semantic_danger_button, semantic_rgb,
    },
    views::call_stage::{
        clamp_context_menu_position, resolve_remote_video_watch_action, CallParticipantBadge,
        RemoteVideoWatchAction,
    },
};

pub const PARTICIPANT_MIXER_STEP: f32 = 0.1;
pub const PARTICIPANT_MIXER_UNITY_GAIN: f32 = 1.0;
pub const PARTICIPANT_MIXER_UNITY_SNAP_RADIUS: f32 = 0.03;
pub const PARTICIPANT_MIXER_SEGMENTS: usize = 20;
pub const PARTICIPANT_MIXER_WIDTH: f32 = 344.0;
pub const PARTICIPANT_MIXER_HEIGHT_VOICE_ONLY: f32 = 152.0;
pub const PARTICIPANT_MIXER_HEIGHT_WITH_STREAM: f32 = 236.0;
pub const PARTICIPANT_MIXER_MODERATION_EXTRA_HEIGHT: f32 = 58.0;

/// Permission-gated voice call moderation capabilities for a specific remote participant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CallParticipantModerationPermissions {
    pub can_disconnect: bool,
    pub can_mute_in_call: bool,
    pub can_unmute_in_call: bool,
}

impl CallParticipantModerationPermissions {
    #[inline]
    pub const fn has_any(self) -> bool {
        self.can_disconnect || self.can_mute_in_call || self.can_unmute_in_call
    }
}

/// Resolves permission-gated call moderation actions for `target_user_id` strictly from
/// `RoomMembersSnapshot`, enforcing 1:1 DM exclusion (S4) and Room v12+ creator immutability,
/// and hiding all controls when the local user lacks permission or the target cannot be verified.
pub fn resolve_call_participant_moderation_permissions(
    snapshot: Option<&RoomMembersSnapshot>,
    local_user_id: Option<&str>,
    target_user_id: &str,
    is_direct: bool,
) -> CallParticipantModerationPermissions {
    if is_direct {
        return CallParticipantModerationPermissions::default();
    }
    let (Some(snap), Some(local_uid)) = (snapshot, local_user_id) else {
        return CallParticipantModerationPermissions::default();
    };
    let target_uid = target_user_id.trim();
    if target_uid.is_empty() || local_uid == target_uid {
        return CallParticipantModerationPermissions::default();
    }
    let Some(target) = snap.members.iter().find(|m| m.user_id == target_uid) else {
        return CallParticipantModerationPermissions::default();
    };
    if target.is_privileged_creator() {
        return CallParticipantModerationPermissions::default();
    }

    let can_disconnect = snap
        .resolve_call_disconnect_strategy(Some(local_uid), target, is_direct)
        .is_some();
    let mute_action = snap.resolve_call_mute_action(Some(local_uid), target, is_direct);
    let can_mute_in_call = mute_action == Some(CallPowerLevelModerationAction::MuteInCall);
    let can_unmute_in_call = mute_action == Some(CallPowerLevelModerationAction::UnmuteInCall);

    CallParticipantModerationPermissions {
        can_disconnect,
        can_mute_in_call,
        can_unmute_in_call,
    }
}

/// Transient state for the floating per-user Volume Mixer / Call Moderation popover.
#[derive(Debug, Clone, PartialEq)]
pub struct ParticipantMixerPopoverState {
    pub participant_id: String,
    /// When `Some`, targets a signaling-only (`call.member`) participant in `signaling_room_id`
    /// so moderators can open the popover and click `[DISCONNECT]` even when not joined to the
    /// call or when the peer is not connected to LiveKit.
    pub signaling_room_id: Option<String>,
    /// Matrix user ID of the signaling-only target when `signaling_room_id` is `Some`.
    pub signaling_user_id: Option<String>,
    pub anchor_pos: (f32, f32),
}

impl ParticipantMixerPopoverState {
    pub fn sfu(participant_id: String, anchor_pos: (f32, f32)) -> Self {
        Self {
            participant_id,
            signaling_room_id: None,
            signaling_user_id: None,
            anchor_pos,
        }
    }

    pub fn signaling(
        key: String,
        room_id: String,
        user_id: String,
        anchor_pos: (f32, f32),
    ) -> Self {
        Self {
            participant_id: key,
            signaling_room_id: Some(room_id),
            signaling_user_id: Some(user_id),
            anchor_pos,
        }
    }

    #[inline]
    pub fn is_signaling_only(&self) -> bool {
        self.signaling_room_id.is_some() && self.signaling_user_id.is_some()
    }
}

/// Returns `true` when the floating moderation popover may be opened on a signaling-only
/// (non-SFU) call participant row in `room_id`:
/// - rejects empty IDs, local self, and 1:1 DM rooms (`room.is_direct`),
/// - when `room_members_for(room_id)` is hydrated, requires at least one permitted call
///   moderation action (`can_disconnect` / `can_mute_in_call` / `can_unmute_in_call`, respecting
///   `can_redact`, power-level hierarchy, and Room v12+ creator immunity),
/// - when `room_members_for(room_id)` is not yet hydrated, returns `true` so right-clicking
///   triggers a lazy `FetchRoomMembers` and surfaces `[DISCONNECT]` as soon as members arrive.
pub fn can_open_signaling_participant_moderation_popover(
    state: &AppState,
    room_id: &str,
    target_user_id: &str,
) -> bool {
    let local_user_id = state.auth.user_id();
    let target_uid = target_user_id.trim();
    if room_id.trim().is_empty() || target_uid.is_empty() || local_user_id == Some(target_uid) {
        return false;
    }
    let is_direct = state
        .rooms
        .iter()
        .find(|r| r.id == room_id)
        .is_some_and(|r| r.is_direct);
    if is_direct {
        return false;
    }
    match state.room_members_for(room_id) {
        Some(snap) => resolve_call_participant_moderation_permissions(
            Some(snap),
            local_user_id,
            target_uid,
            false,
        )
        .has_any(),
        None => true,
    }
}

/// Returns `true` when `room_members_for(room_id)` is already hydrated and confirms the local
/// user has at least one call moderation action (e.g. `[DISCONNECT]`) against `target_user_id`.
pub fn can_moderate_signaling_participant_now(
    state: &AppState,
    room_id: &str,
    target_user_id: &str,
) -> bool {
    let local_user_id = state.auth.user_id();
    let target_uid = target_user_id.trim();
    if room_id.trim().is_empty() || target_uid.is_empty() || local_user_id == Some(target_uid) {
        return false;
    }
    let is_direct = state
        .rooms
        .iter()
        .find(|r| r.id == room_id)
        .is_some_and(|r| r.is_direct);
    if is_direct {
        return false;
    }
    resolve_call_participant_moderation_permissions(
        state.room_members_for(room_id),
        local_user_id,
        target_uid,
        false,
    )
    .has_any()
}

/// Returns `true` when `participant` represents the local self participant.
#[inline]
pub fn is_local_participant(
    participant: &UiParticipantState,
    rtc: &UiRtcState,
    local_user_id: Option<&str>,
) -> bool {
    if rtc.local_participant_id.as_deref() == Some(participant.participant_id.as_str()) {
        return true;
    }
    if let Some(uid) = local_user_id {
        if !uid.trim().is_empty() && !participant.user_id.is_empty() && participant.user_id == uid {
            return true;
        }
    }
    false
}

/// Returns `true` when the per-user Volume Mixer may be opened for `participant`.
#[inline]
pub fn can_open_participant_mixer(
    participant: &UiParticipantState,
    rtc: &UiRtcState,
    local_user_id: Option<&str>,
) -> bool {
    !is_local_participant(participant, rtc, local_user_id)
        && !participant.participant_id.trim().is_empty()
}

/// Collects all remote participants eligible for per-user volume mixing.
pub fn remote_participants_for_mixer<'a>(
    rtc: &'a UiRtcState,
    local_user_id: Option<&str>,
) -> Vec<&'a UiParticipantState> {
    rtc.participants
        .values()
        .filter(|p| can_open_participant_mixer(p, rtc, local_user_id))
        .collect()
}

/// Returns `true` when the Screenshare Audio row should be displayed in the mixer.
#[inline]
pub fn should_show_screenshare_audio_row(participant: &UiParticipantState) -> bool {
    let active_audio = participant.has_screenshare_audio
        && (!participant.has_screenshare_video || participant.screenshare_audio_subscribed);
    active_audio
        || (participant.screenshare_audio_gain() - 1.0).abs() >= 1e-4
        || participant.screenshare_audio_locally_muted()
}

/// Returns the ordered list of audio stream rows visible in the mixer for `participant`.
pub fn visible_mixer_streams_for_participant(
    participant: &UiParticipantState,
    rtc: &UiRtcState,
    local_user_id: Option<&str>,
) -> Vec<UiAudioStreamKind> {
    if !can_open_participant_mixer(participant, rtc, local_user_id) {
        return Vec::new();
    }
    let mut streams = vec![UiAudioStreamKind::Voice];
    if should_show_screenshare_audio_row(participant) {
        streams.push(UiAudioStreamKind::ScreenshareAudio);
    }
    streams
}

/// Closes `popover` if an SFU target's call is inactive or the target participant is missing or local.
pub fn reconcile_participant_mixer_popover(
    popover: &mut Option<ParticipantMixerPopoverState>,
    rtc: &UiRtcState,
    local_user_id: Option<&str>,
) -> bool {
    let Some(active) = popover.as_ref() else {
        return false;
    };
    if active.is_signaling_only() {
        return false;
    }
    let keep = rtc.connection.is_active()
        && rtc
            .participants
            .get(&active.participant_id)
            .is_some_and(|p| can_open_participant_mixer(p, rtc, local_user_id));
    if !keep {
        *popover = None;
        return true;
    }
    false
}

/// Reconciles both SFU volume mixer popovers and signaling-only zombie moderation popovers
/// against live `AppState` and `UiRtcState`, auto-closing when the target leaves/expires or
/// lacks moderation permissions.
pub fn reconcile_participant_mixer_popover_with_state(
    popover: &mut Option<ParticipantMixerPopoverState>,
    state: &AppState,
    rtc: &UiRtcState,
    local_user_id: Option<&str>,
    now_ms: u64,
) -> bool {
    let Some(active) = popover.as_ref() else {
        return false;
    };
    if let (Some(rid), Some(uid)) = (
        active.signaling_room_id.as_deref(),
        active.signaling_user_id.as_deref(),
    ) {
        let still_signaling = state
            .active_call_users_at(rid, now_ms)
            .iter()
            .any(|m| m.user_id == uid);
        let allowed =
            still_signaling && can_open_signaling_participant_moderation_popover(state, rid, uid);
        if !allowed {
            *popover = None;
            return true;
        }
        return false;
    }
    reconcile_participant_mixer_popover(popover, rtc, local_user_id)
}

/// Clamps a participant gain scalar into `MIN_PARTICIPANT_VOL..=MAX_PARTICIPANT_VOL`,
/// defaulting non-finite values to unity `1.0`.
#[inline]
pub fn clamp_participant_gain(gain: f32) -> f32 {
    if !gain.is_finite() {
        return PARTICIPANT_MIXER_UNITY_GAIN;
    }
    gain.clamp(MIN_PARTICIPANT_VOL, MAX_PARTICIPANT_VOL)
}

/// Converts a participant gain scalar (`0.0..=2.0`) to a rounded integer percentage (`0..=200`).
#[inline]
pub fn gain_to_rounded_percent(gain: f32) -> u16 {
    (clamp_participant_gain(gain) * 100.0).round() as u16
}

/// Formats a participant gain scalar (`0.0..=2.0`) as `"0%"`..`"200%"`.
#[inline]
pub fn format_gain_percent(gain: f32) -> String {
    format!("{}%", gain_to_rounded_percent(gain))
}

/// Maps a participant gain scalar (`0.0..=2.0`) to a normalized `0.0..=1.0` slider ratio.
#[inline]
pub fn gain_to_slider_ratio(gain: f32) -> f32 {
    (clamp_participant_gain(gain) / MAX_PARTICIPANT_VOL).clamp(0.0, 1.0)
}

/// Maps a normalized `0.0..=1.0` slider click ratio to a clamped `0.0..=2.0` gain,
/// snapping cleanly to `1.0` unity within [`PARTICIPANT_MIXER_UNITY_SNAP_RADIUS`].
#[inline]
pub fn click_ratio_to_gain(ratio: f32) -> f32 {
    if !ratio.is_finite() {
        return PARTICIPANT_MIXER_UNITY_GAIN;
    }
    let clamped = ratio.clamp(0.0, 1.0);
    if (clamped - 0.5).abs() <= PARTICIPANT_MIXER_UNITY_SNAP_RADIUS {
        return PARTICIPANT_MIXER_UNITY_GAIN;
    }
    let raw = (clamped * MAX_PARTICIPANT_VOL).clamp(MIN_PARTICIPANT_VOL, MAX_PARTICIPANT_VOL);
    ((raw * 100.0).round() / 100.0).clamp(MIN_PARTICIPANT_VOL, MAX_PARTICIPANT_VOL)
}

/// Applies a discrete gain step (e.g. `±0.1`) and clamps cleanly to `0.0..=2.0`.
#[inline]
pub fn step_participant_gain(current_gain: f32, delta: f32) -> f32 {
    let base = clamp_participant_gain(current_gain);
    let step = if delta.is_finite() { delta } else { 0.0 };
    let raw = (base + step).clamp(MIN_PARTICIPANT_VOL, MAX_PARTICIPANT_VOL);
    ((raw * 100.0).round() / 100.0).clamp(MIN_PARTICIPANT_VOL, MAX_PARTICIPANT_VOL)
}

/// Builds a unified `SetParticipantAudioGain` command with clamped gain.
#[inline]
pub fn build_set_gain_command(
    participant_id: &str,
    stream: UiAudioStreamKind,
    gain: f32,
) -> RtcViewCommand {
    RtcViewCommand::SetParticipantAudioGain {
        participant_id: participant_id.to_owned(),
        stream,
        gain: clamp_participant_gain(gain),
    }
}

/// Builds a unified `SetParticipantAudioMuted` toggle command for `stream`.
#[inline]
pub fn build_toggle_mute_command(
    participant: &UiParticipantState,
    stream: UiAudioStreamKind,
) -> RtcViewCommand {
    RtcViewCommand::SetParticipantAudioMuted {
        participant_id: participant.participant_id.clone(),
        stream,
        muted: !participant.is_stream_locally_muted(stream),
    }
}

/// Builds a `ResetParticipantVolumes` command.
#[inline]
pub fn build_reset_volumes_command(participant_id: &str) -> RtcViewCommand {
    RtcViewCommand::ResetParticipantVolumes {
        participant_id: participant_id.to_owned(),
    }
}

/// Builds the server-side Matrix power-level moderation command (`CoreCommand::ModerateCallPowerLevel`)
/// for `[MUTE IN CALL]` / `[UNMUTE IN CALL]` without ever touching local participant volume/mute
/// overrides or emitting any `RtcViewCommand`.
pub fn build_call_moderation_mute_command(
    snapshot: Option<&RoomMembersSnapshot>,
    local_user_id: Option<&str>,
    room_id: &str,
    target_user_id: &str,
    is_direct: bool,
    mute: bool,
) -> Option<CoreCommand> {
    let trimmed_room = room_id.trim();
    let trimmed_target = target_user_id.trim();
    if trimmed_room.is_empty() || trimmed_target.is_empty() {
        return None;
    }
    let perms = resolve_call_participant_moderation_permissions(
        snapshot,
        local_user_id,
        trimmed_target,
        is_direct,
    );
    let action = if mute {
        perms
            .can_mute_in_call
            .then_some(CallPowerLevelModerationAction::MuteInCall)?
    } else {
        perms
            .can_unmute_in_call
            .then_some(CallPowerLevelModerationAction::UnmuteInCall)?
    };
    Some(CoreCommand::ModerateCallPowerLevel {
        room_id: trimmed_room.to_owned(),
        user_id: trimmed_target.to_owned(),
        action,
    })
}

/// Formats the compact inline voice override badge for remote participant rows/tiles.
pub fn format_remote_voice_override_badge(
    voice_gain: f32,
    voice_locally_muted: bool,
) -> Option<String> {
    if voice_locally_muted {
        return Some("[LOCAL MUTE]".to_owned());
    }
    let pct = gain_to_rounded_percent(voice_gain);
    if pct != 100 {
        Some(format!("[{pct}%]"))
    } else {
        None
    }
}

/// Formats the compact inline screenshare audio badge for remote participant rows/tiles/headers.
pub fn format_remote_screenshare_audio_badge(
    has_screenshare_audio: bool,
    stream_gain: f32,
    stream_locally_muted: bool,
) -> Option<String> {
    if !has_screenshare_audio {
        return None;
    }
    if stream_locally_muted {
        return Some("[AUDIO: MUTED]".to_owned());
    }
    let pct = gain_to_rounded_percent(stream_gain);
    if pct != 100 {
        Some(format!("[AUDIO {pct}%]"))
    } else {
        Some("[AUDIO]".to_owned())
    }
}

/// Renders a single independent stream mixer row (`VOICE` or `SCREENSHARE AUDIO`) with
/// `[MUTE]`/`[UNMUTE]`, tabular percentage / `MUTED` badge, `[-]`/`[+]` `10%` steppers,
/// `[100%]` unity snap, and a 20-segment click/drag monochrome slider with a crisp `100%` tick.
pub fn render_participant_stream_control_row(
    id_prefix: &str,
    participant: &UiParticipantState,
    stream: UiAudioStreamKind,
    deafened: bool,
    bridge: RtcViewBridge,
) -> AnyElement {
    let gain = participant.stream_gain(stream);
    let locally_muted = participant.is_stream_locally_muted(stream);
    let slider_disabled = deafened && stream == UiAudioStreamKind::Voice;
    let fill_frac = gain_to_slider_ratio(gain);
    let filled_count = ((fill_frac * PARTICIPANT_MIXER_SEGMENTS as f32).round() as usize)
        .min(PARTICIPANT_MIXER_SEGMENTS);
    let unity_idx = (PARTICIPANT_MIXER_SEGMENTS / 2).saturating_sub(1);

    let stream_tag = match stream {
        UiAudioStreamKind::Voice => "VOICE",
        UiAudioStreamKind::ScreenshareAudio => "SCREENSHARE AUDIO",
    };
    let stream_key = match stream {
        UiAudioStreamKind::Voice => "voice",
        UiAudioStreamKind::ScreenshareAudio => "screen",
    };

    let mut track_cells = Vec::with_capacity(PARTICIPANT_MIXER_SEGMENTS);
    for idx in 0..PARTICIPANT_MIXER_SEGMENTS {
        let seg_gain = if idx == 0 && gain > 0.0 && gain <= 0.11 {
            0.0
        } else {
            click_ratio_to_gain((idx + 1) as f32 / PARTICIPANT_MIXER_SEGMENTS as f32)
        };
        let is_filled = idx < filled_count;
        let is_unity = idx == unity_idx;
        let bg = if slider_disabled || locally_muted {
            if is_filled {
                palette::BORDER_STRONG
            } else {
                palette::BG_VOID
            }
        } else if is_filled {
            palette::PURE_WHITE
        } else {
            palette::BG_VOID
        };

        let pid_down = participant.participant_id.clone();
        let pid_move = participant.participant_id.clone();
        let bridge_down = bridge.clone();
        let bridge_move = bridge.clone();

        track_cells.push(
            div()
                .id(SharedString::from(format!(
                    "{id_prefix}-{stream_key}-seg-{idx}"
                )))
                .flex_1()
                .h(px(14.0))
                .bg(mono_rgb(bg))
                .when(idx + 1 < PARTICIPANT_MIXER_SEGMENTS, |el| {
                    el.border_r_1().border_color(mono_rgb(if is_unity {
                        palette::BORDER_BRIGHT
                    } else {
                        palette::BG_ELEVATED
                    }))
                })
                .when(!slider_disabled, |el| {
                    el.cursor_pointer()
                        .hover(|s| {
                            s.bg(mono_rgb(if is_filled {
                                palette::TEXT_PRIMARY
                            } else {
                                palette::BG_HOVER
                            }))
                        })
                        .on_mouse_down(MouseButton::Left, move |_, _, cx| {
                            cx.stop_propagation();
                            bridge_down.send(build_set_gain_command(&pid_down, stream, seg_gain));
                        })
                        .on_mouse_move(move |ev: &MouseMoveEvent, _, cx| {
                            if ev.pressed_button == Some(MouseButton::Left) {
                                cx.stop_propagation();
                                bridge_move
                                    .send(build_set_gain_command(&pid_move, stream, seg_gain));
                            }
                        })
                })
                .into_any_element(),
        );
    }

    let pid_dec = participant.participant_id.clone();
    let pid_inc = participant.participant_id.clone();
    let pid_unity = participant.participant_id.clone();
    let dec_gain = step_participant_gain(gain, -PARTICIPANT_MIXER_STEP);
    let inc_gain = step_participant_gain(gain, PARTICIPANT_MIXER_STEP);
    let toggle_cmd = build_toggle_mute_command(participant, stream);

    let bridge_dec = bridge.clone();
    let bridge_inc = bridge.clone();
    let bridge_unity = bridge.clone();
    let bridge_mute = bridge;

    div()
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_1))
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(spacing::SPACE_2))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(spacing::SPACE_1))
                        .min_w_0()
                        .child(
                            div()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                .child(stream_tag),
                        )
                        .when(
                            stream == UiAudioStreamKind::Voice && participant.mic_muted_remotely,
                            |row| {
                                row.child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("(MIC OFF)"),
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
                        .child(if locally_muted {
                            div()
                                .px(px(4.0))
                                .py(px(1.0))
                                .bg(mono_rgb(palette::PURE_WHITE))
                                .text_color(mono_rgb(palette::INVERT_FG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child("MUTED")
                        } else {
                            div()
                                .w(px(42.0))
                                .text_right()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(mono_rgb(if slider_disabled {
                                    palette::TEXT_MUTED
                                } else {
                                    palette::PURE_WHITE
                                }))
                                .child(SharedString::from(format_gain_percent(gain)))
                        })
                        .child(
                            mono_toggle_button(
                                SharedString::from(format!("{id_prefix}-{stream_key}-mute")),
                                if locally_muted { "[UNMUTE]" } else { "[MUTE]" },
                                locally_muted,
                            )
                            .px(px(6.0))
                            .py(px(1.0))
                            .on_click(move |_, _, cx| {
                                cx.stop_propagation();
                                bridge_mute.send(toggle_cmd.clone());
                            }),
                        ),
                ),
        )
        .child(
            div()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(
                    mono_ghost_button(
                        SharedString::from(format!("{id_prefix}-{stream_key}-dec")),
                        "[-]",
                    )
                    .px(px(6.0))
                    .py(px(1.0))
                    .when(!slider_disabled, |btn| {
                        btn.on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            bridge_dec.send(build_set_gain_command(&pid_dec, stream, dec_gain));
                        })
                    }),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w(px(100.0))
                        .bg(mono_rgb(palette::BG_VOID))
                        .border_1()
                        .border_color(mono_rgb(if slider_disabled {
                            palette::BORDER_SUBTLE
                        } else {
                            palette::BORDER_STRONG
                        }))
                        .flex()
                        .items_center()
                        .children(track_cells),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!("{id_prefix}-{stream_key}-inc")),
                        "[+]",
                    )
                    .px(px(6.0))
                    .py(px(1.0))
                    .when(!slider_disabled, |btn| {
                        btn.on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            bridge_inc.send(build_set_gain_command(&pid_inc, stream, inc_gain));
                        })
                    }),
                )
                .child(
                    mono_ghost_button(
                        SharedString::from(format!("{id_prefix}-{stream_key}-unity")),
                        "[100%]",
                    )
                    .px(px(6.0))
                    .py(px(1.0))
                    .when(!slider_disabled, |btn| {
                        btn.on_click(move |_, _, cx| {
                            cx.stop_propagation();
                            bridge_unity.send(build_set_gain_command(
                                &pid_unity,
                                stream,
                                PARTICIPANT_MIXER_UNITY_GAIN,
                            ));
                        })
                    }),
                ),
        )
        .into_any_element()
}

/// Renders the root-level floating per-user Volume Mixer / Call Moderation popover.
///
/// Supports both:
/// - Live SFU participants (per-stream volume mixer + moderation controls), and
/// - Signaling-only `call.member` participants (moderation-only `[DISCONNECT]` / `[MUTE IN CALL]`
///   popover usable even when not joined to the call or when the peer is not in LiveKit).
pub fn render_participant_volume_mixer_popover(
    shell: &RatrixShell,
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let popover = shell.participant_mixer_popover.as_ref()?;
    if let (Some(sig_room_id), Some(sig_user_id)) = (
        popover.signaling_room_id.as_deref(),
        popover.signaling_user_id.as_deref(),
    ) {
        return render_signaling_participant_moderation_popover(
            shell,
            sig_room_id,
            sig_user_id,
            popover.anchor_pos,
            window,
            cx,
        );
    }
    let rtc = shell.rtc_state();
    if !rtc.connection.is_active() {
        return None;
    }
    let own_user_id = shell.state().auth.user_id();
    let participant = rtc.participants.get(&popover.participant_id)?;
    if !can_open_participant_mixer(participant, rtc, own_user_id) {
        return None;
    }

    let active_call_room_id = rtc.active_room_id.clone();
    let is_direct = active_call_room_id.as_deref().is_some_and(|rid| {
        shell
            .state()
            .rooms
            .iter()
            .find(|r| r.id == rid)
            .is_some_and(|r| r.is_direct)
    });
    let room_members_snap = active_call_room_id
        .as_deref()
        .and_then(|rid| shell.state().room_members_for(rid));
    let is_server_muted = room_members_snap.is_some_and(|snap| {
        snap.members
            .iter()
            .find(|m| m.user_id == participant.user_id)
            .is_some_and(|m| snap.is_member_muted(m))
    });
    let mod_perms = resolve_call_participant_moderation_permissions(
        room_members_snap,
        own_user_id,
        &participant.user_id,
        is_direct,
    );

    let show_stream = should_show_screenshare_audio_row(participant);
    let popover_h = (if show_stream {
        PARTICIPANT_MIXER_HEIGHT_WITH_STREAM
    } else {
        PARTICIPANT_MIXER_HEIGHT_VOICE_ONLY
    }) + if mod_perms.has_any() {
        PARTICIPANT_MIXER_MODERATION_EXTRA_HEIGHT
    } else {
        0.0
    };
    let (raw_x, raw_y) = popover.anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x,
        raw_y,
        PARTICIPANT_MIXER_WIDTH,
        popover_h,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );

    let has_override = participant.has_custom_audio_override();
    let reset_cmd = build_reset_volumes_command(&participant.participant_id);
    let bridge_reset = shell.rtc_bridge();
    let display_name = if participant.display_name.trim().is_empty() {
        participant.user_id.clone()
    } else {
        participant.display_name.clone()
    };
    let show_mxid =
        !participant.user_id.trim().is_empty() && participant.user_id.trim() != display_name;
    let voice_row = render_participant_stream_control_row(
        "pop-mix",
        participant,
        UiAudioStreamKind::Voice,
        rtc.deafened,
        shell.rtc_bridge(),
    );
    let stream_row = show_stream.then(|| {
        render_participant_stream_control_row(
            "pop-mix",
            participant,
            UiAudioStreamKind::ScreenshareAudio,
            false,
            shell.rtc_bridge(),
        )
    });

    Some(
        div()
            .id("participant-mixer-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_participant_volume_mixer(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_participant_volume_mixer(cx);
                }),
            )
            .child(
                div()
                    .id("participant-mixer-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(PARTICIPANT_MIXER_WIDTH))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    // Header
                    .child(
                        div()
                            .px(px(spacing::SPACE_3))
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
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_1))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                                    .child(SharedString::from(display_name)),
                                            )
                                            .when(is_server_muted, |row| {
                                                row.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .whitespace_nowrap()
                                                        .px(px(4.0))
                                                        .py(px(1.0))
                                                        .bg(semantic_rgb(semantic::DANGER_BG))
                                                        .border_1()
                                                        .border_color(semantic_rgb(
                                                            semantic::DANGER_BORDER,
                                                        ))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(semantic_rgb(
                                                            semantic::DANGER_FG,
                                                        ))
                                                        .child("SERVER MUTED"),
                                                )
                                            }),
                                    )
                                    .when(show_mxid, |col| {
                                        col.child(
                                            div()
                                                .truncate()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child(SharedString::from(
                                                    participant.user_id.clone(),
                                                )),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(spacing::SPACE_1))
                                    .flex_shrink_0()
                                    .child(if has_override {
                                        mono_ghost_button("pop-mix-reset-btn", "[RESET]")
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                bridge_reset.send(reset_cmd.clone());
                                            })
                                            .into_any_element()
                                    } else {
                                        div()
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .bg(mono_rgb(palette::BG_BASE))
                                            .border_1()
                                            .border_color(mono_rgb(palette::BORDER_SUBTLE))
                                            .font_family(typography::FONT_TABULAR_MONO)
                                            .text_size(px(typography::TEXT_2XS))
                                            .text_color(mono_rgb(palette::TEXT_MUTED))
                                            .child("[RESET]")
                                            .into_any_element()
                                    })
                                    .child(
                                        mono_ghost_button("pop-mix-close-btn", "×")
                                            .px(px(6.0))
                                            .py(px(1.0))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.close_participant_volume_mixer(cx);
                                            })),
                                    ),
                            ),
                    )
                    // Body
                    .child(
                        div()
                            .p(px(spacing::SPACE_3))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_2))
                            .when(rtc.deafened, |body| {
                                body.child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_MUTED))
                                        .child("Local deafen active — playback silenced"),
                                )
                            })
                            .child(voice_row)
                            .when_some(stream_row, |body, row| {
                                body.child(mono_hairline_h()).child(row)
                            })
                            .when(mod_perms.has_any(), |body| {
                                let room_for_mute = active_call_room_id.clone().unwrap_or_default();
                                let room_for_disc = room_for_mute.clone();
                                let uid_for_mute = participant.user_id.clone();
                                let uid_for_disc = participant.user_id.clone();
                                body.child(mono_hairline_h()).child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                .child("CALL MODERATION"),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .when(mod_perms.can_mute_in_call, |row| {
                                                    let rid = room_for_mute.clone();
                                                    let uid = uid_for_mute.clone();
                                                    row.child(
                                                        mono_ghost_button(
                                                            "pop-mix-mod-mute-btn",
                                                            "[MUTE IN CALL]",
                                                        )
                                                        .px(px(6.0))
                                                        .py(px(2.0))
                                                        .text_color(semantic_rgb(semantic::WARN_FG))
                                                        .border_1()
                                                        .border_color(semantic_rgb(
                                                            semantic::WARN_BORDER,
                                                        ))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.mute_call_participant(
                                                                    rid.clone(),
                                                                    uid.clone(),
                                                                    true,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                })
                                                .when(mod_perms.can_unmute_in_call, |row| {
                                                    let rid = room_for_mute.clone();
                                                    let uid = uid_for_mute.clone();
                                                    row.child(
                                                        mono_ghost_button(
                                                            "pop-mix-mod-unmute-btn",
                                                            "[UNMUTE IN CALL]",
                                                        )
                                                        .px(px(6.0))
                                                        .py(px(2.0))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.mute_call_participant(
                                                                    rid.clone(),
                                                                    uid.clone(),
                                                                    false,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                })
                                                .when(mod_perms.can_disconnect, |row| {
                                                    let rid = room_for_disc.clone();
                                                    let uid = uid_for_disc.clone();
                                                    row.child(
                                                        semantic_danger_button(
                                                            "pop-mix-mod-disconnect-btn",
                                                            "[DISCONNECT]",
                                                            true,
                                                        )
                                                        .px(px(6.0))
                                                        .py(px(2.0))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.disconnect_call_participant(
                                                                    rid.clone(),
                                                                    uid.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                }),
                                        ),
                                )
                            }),
                    ),
            )
            .into_any_element(),
    )
}

fn render_signaling_participant_moderation_popover(
    shell: &RatrixShell,
    room_id: &str,
    target_user_id: &str,
    anchor_pos: (f32, f32),
    window: &Window,
    cx: &mut Context<RatrixShell>,
) -> Option<AnyElement> {
    let state = shell.state();
    if !can_open_signaling_participant_moderation_popover(state, room_id, target_user_id) {
        return None;
    }
    let own_user_id = state.auth.user_id();
    let is_direct = state
        .rooms
        .iter()
        .find(|r| r.id == room_id)
        .is_some_and(|r| r.is_direct);
    let room_members_snap = state.room_members_for(room_id);
    let is_server_muted = room_members_snap.is_some_and(|snap| {
        snap.members
            .iter()
            .find(|m| m.user_id == target_user_id)
            .is_some_and(|m| snap.is_member_muted(m))
    });
    let mod_perms = resolve_call_participant_moderation_permissions(
        room_members_snap,
        own_user_id,
        target_user_id,
        is_direct,
    );
    let display_name = state
        .known_display_name_for_sender(room_id, target_user_id)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| target_user_id.to_owned());
    let show_mxid = target_user_id.trim() != display_name;

    let popover_h = 132.0;
    let (raw_x, raw_y) = anchor_pos;
    let viewport = window.viewport_size();
    let (x, y) = clamp_context_menu_position(
        raw_x,
        raw_y,
        PARTICIPANT_MIXER_WIDTH,
        popover_h,
        f32::from(viewport.width),
        f32::from(viewport.height),
    );
    let room_owned = room_id.to_owned();
    let uid_owned = target_user_id.to_owned();

    Some(
        div()
            .id("participant-mixer-backdrop")
            .occlude()
            .absolute()
            .inset_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.close_participant_volume_mixer(cx);
                }),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, _, cx| {
                    this.close_participant_volume_mixer(cx);
                }),
            )
            .child(
                div()
                    .id("participant-mixer-popover")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(PARTICIPANT_MIXER_WIDTH))
                    .bg(mono_rgb(palette::BG_BASE))
                    .border_1()
                    .border_color(mono_rgb(palette::BORDER_BRIGHT))
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .on_mouse_down(MouseButton::Right, |_, _, cx| {
                        cx.stop_propagation();
                    })
                    .child(
                        div()
                            .px(px(spacing::SPACE_3))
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
                                    .min_w_0()
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(spacing::SPACE_1))
                                            .min_w_0()
                                            .child(
                                                div()
                                                    .min_w_0()
                                                    .truncate()
                                                    .font_family(typography::FONT_TABULAR_MONO)
                                                    .text_size(px(typography::TEXT_XS))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(mono_rgb(palette::PURE_WHITE))
                                                    .child(SharedString::from(display_name)),
                                            )
                                            .when(is_server_muted, |row| {
                                                row.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .whitespace_nowrap()
                                                        .px(px(4.0))
                                                        .py(px(1.0))
                                                        .bg(semantic_rgb(semantic::DANGER_BG))
                                                        .border_1()
                                                        .border_color(semantic_rgb(
                                                            semantic::DANGER_BORDER,
                                                        ))
                                                        .font_family(typography::FONT_TABULAR_MONO)
                                                        .text_size(px(typography::TEXT_2XS))
                                                        .font_weight(FontWeight::BOLD)
                                                        .text_color(semantic_rgb(
                                                            semantic::DANGER_FG,
                                                        ))
                                                        .child("SERVER MUTED"),
                                                )
                                            }),
                                    )
                                    .when(show_mxid, |col| {
                                        col.child(
                                            div()
                                                .truncate()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .text_color(mono_rgb(palette::TEXT_MUTED))
                                                .child(SharedString::from(
                                                    target_user_id.to_owned(),
                                                )),
                                        )
                                    }),
                            )
                            .child(
                                mono_ghost_button("pop-mix-close-btn", "×")
                                    .px(px(6.0))
                                    .py(px(1.0))
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_participant_volume_mixer(cx);
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .p(px(spacing::SPACE_3))
                            .flex()
                            .flex_col()
                            .gap(px(spacing::SPACE_2))
                            .child(
                                div()
                                    .font_family(typography::FONT_TABULAR_MONO)
                                    .text_size(px(typography::TEXT_2XS))
                                    .text_color(mono_rgb(palette::TEXT_MUTED))
                                    .child("SIGNALLING ONLY — NOT CONNECTED TO SFU"),
                            )
                            .when(room_members_snap.is_none(), |body| {
                                body.child(
                                    div()
                                        .font_family(typography::FONT_TABULAR_MONO)
                                        .text_size(px(typography::TEXT_2XS))
                                        .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                        .child("Checking call moderation permissions..."),
                                )
                            })
                            .when(mod_perms.has_any(), |body| {
                                let room_for_mute = room_owned.clone();
                                let room_for_disc = room_owned.clone();
                                let uid_for_mute = uid_owned.clone();
                                let uid_for_disc = uid_owned.clone();
                                body.child(mono_hairline_h()).child(
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(spacing::SPACE_1))
                                        .child(
                                            div()
                                                .font_family(typography::FONT_TABULAR_MONO)
                                                .text_size(px(typography::TEXT_2XS))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(mono_rgb(palette::TEXT_SECONDARY))
                                                .child("CALL MODERATION"),
                                        )
                                        .child(
                                            div()
                                                .flex()
                                                .items_center()
                                                .gap(px(spacing::SPACE_2))
                                                .when(mod_perms.can_mute_in_call, |row| {
                                                    let rid = room_for_mute.clone();
                                                    let uid = uid_for_mute.clone();
                                                    row.child(
                                                        mono_ghost_button(
                                                            "pop-mix-mod-mute-btn",
                                                            "[MUTE IN CALL]",
                                                        )
                                                        .px(px(6.0))
                                                        .py(px(2.0))
                                                        .text_color(semantic_rgb(semantic::WARN_FG))
                                                        .border_1()
                                                        .border_color(semantic_rgb(
                                                            semantic::WARN_BORDER,
                                                        ))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.mute_call_participant(
                                                                    rid.clone(),
                                                                    uid.clone(),
                                                                    true,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                })
                                                .when(mod_perms.can_unmute_in_call, |row| {
                                                    let rid = room_for_mute.clone();
                                                    let uid = uid_for_mute.clone();
                                                    row.child(
                                                        mono_ghost_button(
                                                            "pop-mix-mod-unmute-btn",
                                                            "[UNMUTE IN CALL]",
                                                        )
                                                        .px(px(6.0))
                                                        .py(px(2.0))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.mute_call_participant(
                                                                    rid.clone(),
                                                                    uid.clone(),
                                                                    false,
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                })
                                                .when(mod_perms.can_disconnect, |row| {
                                                    let rid = room_for_disc.clone();
                                                    let uid = uid_for_disc.clone();
                                                    row.child(
                                                        semantic_danger_button(
                                                            "pop-mix-mod-disconnect-btn",
                                                            "[DISCONNECT]",
                                                            true,
                                                        )
                                                        .px(px(6.0))
                                                        .py(px(2.0))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                cx.stop_propagation();
                                                                this.disconnect_call_participant(
                                                                    rid.clone(),
                                                                    uid.clone(),
                                                                    cx,
                                                                );
                                                            },
                                                        )),
                                                    )
                                                }),
                                        ),
                                )
                            }),
                    ),
            )
            .into_any_element(),
    )
}

/// Status/mixer badges rendered on the second line of a sidebar voice participant row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SidebarParticipantStatusBadges {
    pub server_muted: bool,
    pub muted: bool,
    pub deafened: bool,
    pub voice_override: bool,
    pub live: bool,
    pub audio: bool,
    pub watch_action: bool,
    pub testing_mic: bool,
}

impl SidebarParticipantStatusBadges {
    /// Returns `true` when any status/mixer badge should be rendered.
    #[inline]
    pub fn has_any(self) -> bool {
        self.server_muted
            || self.muted
            || self.deafened
            || self.voice_override
            || self.live
            || self.audio
            || self.watch_action
            || self.testing_mic
    }

    /// Returns `true` when the row needs a second line for badges instead of a single clean line.
    #[inline]
    pub fn needs_second_line(self) -> bool {
        self.has_any()
    }
}

/// Pure predicate selecting which sidebar voice participant status badges are active.
pub fn sidebar_participant_status_badges(
    badge: &CallParticipantBadge,
) -> SidebarParticipantStatusBadges {
    if !badge.is_sfu_connected {
        return SidebarParticipantStatusBadges {
            server_muted: badge.is_server_muted,
            ..Default::default()
        };
    }
    let watch_action = !badge.is_local
        && resolve_remote_video_watch_action(
            badge.video_track_id.as_deref(),
            badge.is_watching_screen,
        ) != RemoteVideoWatchAction::None;
    let deafened = badge.is_local && badge.is_deafened;
    let server_muted = badge.is_server_muted;
    SidebarParticipantStatusBadges {
        server_muted,
        muted: !server_muted
            && if badge.is_local {
                badge.is_muted && !deafened
            } else {
                badge.mic_muted_remotely
            },
        deafened,
        voice_override: !badge.is_local && badge.voice_override_badge.is_some(),
        live: badge.is_sharing_screen,
        audio: badge.is_sharing_screen && badge.has_screenshare_audio,
        watch_action,
        testing_mic: badge.testing_mic,
    }
}

/// Left padding (px) that aligns second-line badges under the username after the fixed
/// `6px` geometric presence square, `4px` gap, avatar tile (`14px` compact / `18px` regular),
/// and `4px` gap.
#[inline]
pub fn sidebar_badge_indent_px(compact: bool) -> f32 {
    if compact {
        28.0
    } else {
        32.0
    }
}

/// Shared sidebar voice participant row renderer for Layout A and Layout B.
///
/// Renders both live SFU participants (when the local user is in that room's call, with speaking
/// highlight, mute/deaf/LIVE badges, and `[VOL]` mixer) and MatrixRTC signaling-only participants
/// (when not yet joined, cleanly omitting `[VOL]`/mixer actions).
pub fn render_sidebar_voice_participant_row(
    shell: &mut RatrixShell,
    id_prefix: &'static str,
    room_id: &str,
    badge: &CallParticipantBadge,
    mixer_open_for_peer: bool,
    compact: bool,
    cx: &mut Context<RatrixShell>,
) -> AnyElement {
    let can_mix = badge.is_sfu_connected && !badge.is_local;
    let signaling_mod_uid = (!badge.is_sfu_connected && !badge.is_local)
        .then_some(badge.user_id.as_deref())
        .flatten()
        .filter(|uid| {
            can_open_signaling_participant_moderation_popover(shell.state(), room_id, uid)
        })
        .map(str::to_owned);
    let show_signaling_mod_btn = signaling_mod_uid
        .as_deref()
        .is_some_and(|uid| can_moderate_signaling_participant_now(shell.state(), room_id, uid));
    let presence_filled = !badge.is_sfu_connected || badge.is_speaking;
    let text_col = if badge.is_speaking {
        palette::PURE_WHITE
    } else if !badge.is_sfu_connected {
        palette::TEXT_PRIMARY
    } else {
        palette::TEXT_SECONDARY
    };
    let avatar_size = if compact { 14.0 } else { 18.0 };
    let avatar_el = render_avatar_or_monogram(
        shell,
        SharedString::from(format!("{id_prefix}-voice-avatar-{room_id}-{}", badge.key)),
        badge.avatar_url.as_deref(),
        &badge.initials,
        avatar_size,
    );
    let pid_ctx = badge.key.clone();
    let pid_audio = badge.key.clone();
    let pid_vol = badge.key.clone();
    let pid_watch = badge.key.clone();
    let sig_key_ctx = badge.key.clone();
    let sig_key_btn = badge.key.clone();
    let sig_room_ctx = room_id.to_owned();
    let sig_room_btn = room_id.to_owned();
    let watch_action = if !can_mix {
        RemoteVideoWatchAction::None
    } else {
        resolve_remote_video_watch_action(badge.video_track_id.as_deref(), badge.is_watching_screen)
    };
    let status_badges = sidebar_participant_status_badges(badge);

    div()
        .id(SharedString::from(format!(
            "{id_prefix}-voice-peer-{room_id}-{}",
            badge.key
        )))
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .px(px(spacing::SPACE_1))
        .py(px(2.0))
        .when(can_mix, |row| {
            row.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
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
        })
        .when_some(signaling_mod_uid.clone(), |row, uid_ctx| {
            row.hover(|s| s.bg(mono_rgb(palette::BG_HOVER)))
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        this.open_signaling_participant_moderation_popover(
                            sig_key_ctx.clone(),
                            sig_room_ctx.clone(),
                            uid_ctx.clone(),
                            f32::from(ev.position.x),
                            f32::from(ev.position.y),
                            cx,
                        );
                    }),
                )
        })
        .flex()
        .flex_col()
        .gap(px(spacing::SPACE_MICRO))
        .child(
            // Line 1: fixed geometric presence indicator + avatar + username + optional [VOL]/[MOD].
            div()
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap(px(spacing::SPACE_1))
                .child(if presence_filled {
                    div()
                        .w(px(6.0))
                        .h(px(6.0))
                        .flex_shrink_0()
                        .bg(semantic_rgb(semantic::OK_FG))
                } else {
                    div()
                        .w(px(6.0))
                        .h(px(6.0))
                        .flex_shrink_0()
                        .border_1()
                        .border_color(mono_rgb(palette::TEXT_MUTED))
                })
                .child(avatar_el)
                .child(
                    div()
                        .min_w_0()
                        .flex_1()
                        .truncate()
                        .font_family(typography::FONT_TABULAR_MONO)
                        .text_size(px(if compact {
                            typography::TEXT_2XS
                        } else {
                            typography::TEXT_XS
                        }))
                        .when(badge.is_speaking, |el| el.font_weight(FontWeight::BOLD))
                        .text_color(mono_rgb(text_col))
                        .child(SharedString::from(badge.display_name.clone())),
                )
                .when(can_mix, |row| {
                    row.child(
                        div().flex_shrink_0().child(
                            mono_toggle_button(
                                SharedString::from(format!(
                                    "{id_prefix}-voice-vol-{room_id}-{}",
                                    badge.key
                                )),
                                "[VOL]",
                                mixer_open_for_peer,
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
                    )
                })
                .when_some(
                    show_signaling_mod_btn
                        .then_some(signaling_mod_uid)
                        .flatten(),
                    |row, uid_btn| {
                        row.child(
                            div().flex_shrink_0().child(
                                mono_toggle_button(
                                    SharedString::from(format!(
                                        "{id_prefix}-voice-mod-{room_id}-{}",
                                        badge.key
                                    )),
                                    "[MOD]",
                                    mixer_open_for_peer,
                                )
                                .px(px(4.0))
                                .py(px(1.0))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, ev: &MouseDownEvent, _, cx| {
                                        cx.stop_propagation();
                                        this.toggle_signaling_participant_moderation_popover(
                                            sig_key_btn.clone(),
                                            sig_room_btn.clone(),
                                            uid_btn.clone(),
                                            f32::from(ev.position.x),
                                            f32::from(ev.position.y),
                                            cx,
                                        );
                                    }),
                                ),
                            ),
                        )
                    },
                ),
        )
        .when(status_badges.needs_second_line(), |row| {
            // Line 2: status/mixer badges wrap cleanly under the username at 196px/240px widths.
            row.child(
                div()
                    .min_w_0()
                    .pl(px(sidebar_badge_indent_px(compact)))
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(spacing::SPACE_1))
                    .when(status_badges.testing_mic, |badges| {
                        badges.child(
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
                    .when(status_badges.server_muted, |badges| {
                        badges.child(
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
                    .when(status_badges.deafened, |badges| {
                        badges.child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .text_color(semantic_rgb(semantic::DANGER_FG))
                                .child("DEAF"),
                        )
                    })
                    .when(status_badges.muted, |badges| {
                        badges.child(
                            div()
                                .flex_shrink_0()
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(if badge.is_local {
                                    FontWeight::BOLD
                                } else {
                                    FontWeight::NORMAL
                                })
                                .text_color(if badge.is_local {
                                    semantic_rgb(semantic::DANGER_FG)
                                } else {
                                    mono_rgb(palette::TEXT_MUTED)
                                })
                                .child("MUTED"),
                        )
                    })
                    .when_some(
                        status_badges
                            .voice_override
                            .then_some(badge.voice_override_badge.clone())
                            .flatten(),
                        |badges, label| {
                            badges.child(mono_inline_audio_badge(
                                SharedString::from(format!(
                                    "{id_prefix}-voice-ovr-{room_id}-{}",
                                    badge.key
                                )),
                                label,
                                badge.voice_locally_muted,
                                false,
                            ))
                        },
                    )
                    .when(status_badges.live, |badges| {
                        badges.child(
                            div()
                                .flex_shrink_0()
                                .px(px(3.0))
                                .bg(mono_rgb(palette::PURE_WHITE))
                                .text_color(mono_rgb(palette::INVERT_FG))
                                .font_family(typography::FONT_TABULAR_MONO)
                                .text_size(px(typography::TEXT_2XS))
                                .font_weight(FontWeight::BOLD)
                                .child("LIVE"),
                        )
                    })
                    .when(status_badges.audio, |badges| {
                        if badge.is_local {
                            badges.child(mono_screenshare_audio_badge())
                        } else {
                            let audio_label = badge
                                .screenshare_audio_badge
                                .clone()
                                .unwrap_or_else(|| "[AUDIO]".to_owned());
                            badges.child(
                                mono_inline_audio_badge(
                                    SharedString::from(format!(
                                        "{id_prefix}-voice-aud-{room_id}-{}",
                                        badge.key
                                    )),
                                    audio_label,
                                    badge.screenshare_audio_locally_muted,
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
                    .when(status_badges.watch_action, |badges| {
                        let pid_btn = pid_watch.clone();
                        match watch_action.clone() {
                            RemoteVideoWatchAction::Watching { track_id } => badges.child(
                                mono_ghost_button(
                                    SharedString::from(format!(
                                        "{id_prefix}-voice-watch-{room_id}-{}",
                                        badge.key
                                    )),
                                    "[STOP WATCHING]",
                                )
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .px(px(4.0))
                                .py(px(1.0))
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.set_remote_video_watching(
                                            pid_btn.clone(),
                                            track_id.clone(),
                                            false,
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                            RemoteVideoWatchAction::Stopped { track_id } => badges.child(
                                mono_toggle_button(
                                    SharedString::from(format!(
                                        "{id_prefix}-voice-watch-{room_id}-{}",
                                        badge.key
                                    )),
                                    "[WATCH STREAM]",
                                    false,
                                )
                                .flex_shrink_0()
                                .whitespace_nowrap()
                                .px(px(4.0))
                                .py(px(1.0))
                                .on_click(cx.listener(
                                    move |this, _, window, cx| {
                                        this.set_remote_video_watching(
                                            pid_btn.clone(),
                                            track_id.clone(),
                                            true,
                                            window,
                                            cx,
                                        );
                                    },
                                )),
                            ),
                            RemoteVideoWatchAction::None => badges,
                        }
                    }),
            )
        })
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rtc_bridge::{UiCallConnectionState, UiParticipantAudio};

    fn make_participant(
        participant_id: &str,
        user_id: &str,
        display_name: &str,
        has_screenshare_audio: bool,
    ) -> UiParticipantState {
        UiParticipantState {
            participant_id: participant_id.to_owned(),
            user_id: user_id.to_owned(),
            device_id: "DEV".to_owned(),
            display_name: display_name.to_owned(),
            audio: UiParticipantAudio::default(),
            is_speaking: false,
            mic_muted_remotely: false,
            has_screenshare_video: has_screenshare_audio,
            screenshare_video_track_ids: if has_screenshare_audio {
                vec!["TR_SCREEN".to_owned()]
            } else {
                Vec::new()
            },
            screenshare_video_subscribed: has_screenshare_audio,
            has_screenshare_audio,
            screenshare_audio_track_ids: if has_screenshare_audio {
                vec!["TR_SAUD".to_owned()]
            } else {
                Vec::new()
            },
            screenshare_audio_subscribed: has_screenshare_audio,
            e2ee_key_installed: true,
            testing_mic: false,
        }
    }

    #[test]
    fn gain_formatting_and_slider_step_math_clamp_and_snap_cleanly() {
        assert_eq!(format_gain_percent(0.0), "0%");
        assert_eq!(format_gain_percent(1.0), "100%");
        assert_eq!(format_gain_percent(2.0), "200%");
        assert_eq!(format_gain_percent(-0.5), "0%");
        assert_eq!(format_gain_percent(3.75), "200%");
        assert_eq!(format_gain_percent(f32::NAN), "100%");

        assert_eq!(gain_to_slider_ratio(0.0), 0.0);
        assert!((gain_to_slider_ratio(1.0) - 0.5).abs() < 1e-6);
        assert_eq!(gain_to_slider_ratio(2.0), 1.0);
        assert_eq!(gain_to_slider_ratio(5.0), 1.0);

        assert_eq!(step_participant_gain(1.95, PARTICIPANT_MIXER_STEP), 2.0);
        assert_eq!(step_participant_gain(0.05, -PARTICIPANT_MIXER_STEP), 0.0);
        assert_eq!(step_participant_gain(0.9, PARTICIPANT_MIXER_STEP), 1.0);
        assert_eq!(step_participant_gain(1.1, -PARTICIPANT_MIXER_STEP), 1.0);

        assert_eq!(click_ratio_to_gain(0.0), 0.0);
        assert_eq!(click_ratio_to_gain(0.5), 1.0);
        assert_eq!(click_ratio_to_gain(0.48), 1.0);
        assert_eq!(click_ratio_to_gain(0.52), 1.0);
        assert_eq!(click_ratio_to_gain(1.0), 2.0);
        assert_eq!(click_ratio_to_gain(f32::NAN), 1.0);
    }

    #[test]
    fn mixer_visibility_excludes_local_and_gates_screenshare_audio_row() {
        let mut rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_room_id: Some("!voice:hs".to_owned()),
            local_participant_id: Some("p-self".to_owned()),
            ..Default::default()
        };
        let self_p = make_participant("p-self", "@alice:hs", "Alice", true);
        let self_by_mxid = make_participant("p-other-dev", "@alice:hs", "Alice", true);
        let bob_voice_only = make_participant("p-bob", "@bob:hs", "Bob", false);
        let mut carol_override = make_participant("p-carol", "@carol:hs", "Carol", false);
        carol_override.audio.stream_volume = 1.4;
        let dave_share = make_participant("p-dave", "@dave:hs", "Dave", true);

        rtc.participants.insert("p-self".to_owned(), self_p.clone());
        rtc.participants
            .insert("p-other-dev".to_owned(), self_by_mxid.clone());
        rtc.participants
            .insert("p-bob".to_owned(), bob_voice_only.clone());
        rtc.participants
            .insert("p-carol".to_owned(), carol_override.clone());
        rtc.participants
            .insert("p-dave".to_owned(), dave_share.clone());

        assert!(!can_open_participant_mixer(
            &self_p,
            &rtc,
            Some("@alice:hs")
        ));
        assert!(!can_open_participant_mixer(
            &self_by_mxid,
            &rtc,
            Some("@alice:hs")
        ));
        assert!(visible_mixer_streams_for_participant(&self_p, &rtc, Some("@alice:hs")).is_empty());

        assert_eq!(
            visible_mixer_streams_for_participant(&bob_voice_only, &rtc, Some("@alice:hs")),
            vec![UiAudioStreamKind::Voice]
        );
        assert_eq!(
            visible_mixer_streams_for_participant(&carol_override, &rtc, Some("@alice:hs")),
            vec![
                UiAudioStreamKind::Voice,
                UiAudioStreamKind::ScreenshareAudio
            ]
        );
        assert_eq!(
            visible_mixer_streams_for_participant(&dave_share, &rtc, Some("@alice:hs")),
            vec![
                UiAudioStreamKind::Voice,
                UiAudioStreamKind::ScreenshareAudio
            ]
        );

        let remote_ids: Vec<&str> = remote_participants_for_mixer(&rtc, Some("@alice:hs"))
            .into_iter()
            .map(|p| p.participant_id.as_str())
            .collect();
        assert_eq!(remote_ids, vec!["p-bob", "p-carol", "p-dave"]);

        // Reconciliation closes popover if peer leaves or call disconnects.
        let mut pop = Some(ParticipantMixerPopoverState::sfu(
            "p-bob".to_owned(),
            (100.0, 200.0),
        ));
        assert!(!reconcile_participant_mixer_popover(
            &mut pop,
            &rtc,
            Some("@alice:hs")
        ));
        assert!(pop.is_some());

        rtc.participants.remove("p-bob");
        assert!(reconcile_participant_mixer_popover(
            &mut pop,
            &rtc,
            Some("@alice:hs")
        ));
        assert!(pop.is_none());
    }

    #[test]
    fn command_builders_and_inline_badges_stay_independent_across_streams() {
        let mut bob = make_participant("p-bob", "@bob:hs", "Bob", true);
        bob.audio.voice_volume = 1.5;
        bob.audio.voice_muted = false;
        bob.audio.stream_volume = 0.6;
        bob.audio.stream_muted = true;

        assert_eq!(
            build_set_gain_command(&bob.participant_id, UiAudioStreamKind::Voice, 1.5),
            RtcViewCommand::SetParticipantAudioGain {
                participant_id: "p-bob".to_owned(),
                stream: UiAudioStreamKind::Voice,
                gain: 1.5,
            }
        );
        assert_eq!(
            build_toggle_mute_command(&bob, UiAudioStreamKind::Voice),
            RtcViewCommand::SetParticipantAudioMuted {
                participant_id: "p-bob".to_owned(),
                stream: UiAudioStreamKind::Voice,
                muted: true,
            }
        );
        assert_eq!(
            build_toggle_mute_command(&bob, UiAudioStreamKind::ScreenshareAudio),
            RtcViewCommand::SetParticipantAudioMuted {
                participant_id: "p-bob".to_owned(),
                stream: UiAudioStreamKind::ScreenshareAudio,
                muted: false,
            }
        );
        assert_eq!(
            build_reset_volumes_command(&bob.participant_id),
            RtcViewCommand::ResetParticipantVolumes {
                participant_id: "p-bob".to_owned(),
            }
        );

        assert_eq!(format_remote_voice_override_badge(1.0, false), None);
        assert_eq!(
            format_remote_voice_override_badge(1.5, false),
            Some("[150%]".to_owned())
        );
        assert_eq!(
            format_remote_voice_override_badge(1.5, true),
            Some("[LOCAL MUTE]".to_owned())
        );

        assert_eq!(
            format_remote_screenshare_audio_badge(false, 1.4, true),
            None
        );
        assert_eq!(
            format_remote_screenshare_audio_badge(true, 1.0, false),
            Some("[AUDIO]".to_owned())
        );
        assert_eq!(
            format_remote_screenshare_audio_badge(true, 1.4, false),
            Some("[AUDIO 140%]".to_owned())
        );
        assert_eq!(
            format_remote_screenshare_audio_badge(true, 1.4, true),
            Some("[AUDIO: MUTED]".to_owned())
        );
    }

    #[test]
    fn sidebar_participant_status_badges_gate_second_line_and_badge_visibility() {
        let base = CallParticipantBadge {
            key: "p-1".to_owned(),
            user_id: Some("@alice:hs".to_owned()),
            display_name: "Alice".to_owned(),
            initials: "A".to_owned(),
            avatar_url: None,
            is_local: false,
            is_sfu_connected: true,
            is_speaking: false,
            is_muted: false,
            is_deafened: false,
            is_server_muted: false,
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
        };

        // Clean participant: no badges -> single line.
        let clean = sidebar_participant_status_badges(&base);
        assert!(!clean.has_any());
        assert!(!clean.needs_second_line());

        // Remote mute uses `mic_muted_remotely`, not `is_muted`.
        let mut remote_muted = base.clone();
        remote_muted.is_muted = true;
        assert!(!sidebar_participant_status_badges(&remote_muted).has_any());
        remote_muted.mic_muted_remotely = true;
        let badges = sidebar_participant_status_badges(&remote_muted);
        assert!(badges.muted);
        assert!(!badges.voice_override && !badges.live && !badges.audio);
        assert!(badges.needs_second_line());

        // Local mute uses `is_muted`.
        let mut local_muted = base.clone();
        local_muted.is_local = true;
        local_muted.is_muted = true;
        assert!(sidebar_participant_status_badges(&local_muted).muted);

        // Server-muted local user who is also deafened keeps BOTH `server_muted` (MOD MUTED)
        // and `deafened` (DEAF) visible, while suppressing redundant plain `muted`.
        let mut local_deaf_server_muted = local_muted.clone();
        local_deaf_server_muted.is_deafened = true;
        local_deaf_server_muted.is_server_muted = true;
        let deaf_mod_badges = sidebar_participant_status_badges(&local_deaf_server_muted);
        assert!(deaf_mod_badges.server_muted);
        assert!(deaf_mod_badges.deafened);
        assert!(!deaf_mod_badges.muted);
        assert!(deaf_mod_badges.needs_second_line());

        // Server-muted remote participant shows `server_muted` instead of plain `muted`.
        let mut remote_server_muted = base.clone();
        remote_server_muted.mic_muted_remotely = true;
        remote_server_muted.is_server_muted = true;
        let remote_mod_badges = sidebar_participant_status_badges(&remote_server_muted);
        assert!(remote_mod_badges.server_muted);
        assert!(!remote_mod_badges.muted);

        // Gain/local-mute override badge only applies to remote participants.
        let mut remote_override = base.clone();
        remote_override.voice_override_badge = Some("[150%]".to_owned());
        let badges = sidebar_participant_status_badges(&remote_override);
        assert!(badges.voice_override);
        assert!(badges.needs_second_line());
        let mut local_override = remote_override.clone();
        local_override.is_local = true;
        assert!(!sidebar_participant_status_badges(&local_override).voice_override);

        // Screenshare shows LIVE; AUDIO only when screenshare audio is active.
        let mut live_only = base.clone();
        live_only.is_sharing_screen = true;
        let badges = sidebar_participant_status_badges(&live_only);
        assert!(badges.live && !badges.audio);
        assert!(badges.needs_second_line());

        let mut live_audio = live_only;
        live_audio.has_screenshare_audio = true;
        live_audio.screenshare_audio_badge = Some("[AUDIO 140%]".to_owned());
        let badges = sidebar_participant_status_badges(&live_audio);
        assert!(badges.live && badges.audio);
        assert!(badges.needs_second_line());

        // Audio flag without sharing does not produce an AUDIO badge.
        let mut audio_without_share = base;
        audio_without_share.has_screenshare_audio = true;
        assert!(!sidebar_participant_status_badges(&audio_without_share).audio);

        // TESTING MIC badge triggers second line for both local and remote peers.
        let testing = CallParticipantBadge {
            testing_mic: true,
            ..audio_without_share
        };
        let badges = sidebar_participant_status_badges(&testing);
        assert!(badges.testing_mic);
        assert!(badges.needs_second_line());

        // Remote published video triggers `watch_action` for both watching and stopped states;
        // when watching is stopped, active `audio` badge hides (video+audio unsubscribed) while
        // `live` and `watch_action` ([WATCH STREAM]) remain visible.
        let mut remote_watching = CallParticipantBadge {
            is_sharing_screen: true,
            video_track_id: Some("TR_1".to_owned()),
            is_watching_screen: true,
            has_screenshare_audio: true,
            screenshare_audio_badge: Some("[AUDIO]".to_owned()),
            testing_mic: false,
            ..testing.clone()
        };
        let b_watch = sidebar_participant_status_badges(&remote_watching);
        assert!(b_watch.live && b_watch.audio && b_watch.watch_action);
        assert!(b_watch.needs_second_line());

        remote_watching.is_watching_screen = false;
        remote_watching.has_screenshare_audio = false;
        remote_watching.screenshare_audio_badge = None;
        let b_stopped = sidebar_participant_status_badges(&remote_watching);
        assert!(b_stopped.live && !b_stopped.audio && b_stopped.watch_action);

        let mut local_sharing = remote_watching;
        local_sharing.is_local = true;
        assert!(!sidebar_participant_status_badges(&local_sharing).watch_action);
    }

    #[test]
    fn sidebar_badge_indent_aligns_with_fixed_presence_square_and_avatar() {
        // Compact: 6px square + 4px gap + 14px avatar + 4px gap = 28px.
        assert_eq!(sidebar_badge_indent_px(true), 28.0);
        // Regular: 6px square + 4px gap + 18px avatar + 4px gap = 32px.
        assert_eq!(sidebar_badge_indent_px(false), 32.0);
    }

    #[test]
    fn participant_menu_moderation_gating_enforces_pl_and_creator_immutability() {
        use ratrix_core::{
            RoomMemberItem, RoomMemberMembership, RoomMemberRole, PRIVILEGED_CREATOR_POWER_LEVEL,
        };

        let regular = RoomMemberItem {
            user_id: "@bob:hs".to_owned(),
            display_name: "Bob".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 0,
            role: RoomMemberRole::Member,
        };
        let muted_regular = RoomMemberItem {
            user_id: "@muted:hs".to_owned(),
            display_name: "Muted".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: -1,
            role: RoomMemberRole::Member,
        };
        let creator = RoomMemberItem {
            user_id: "@creator:hs".to_owned(),
            display_name: "Creator".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
            role: RoomMemberRole::Admin,
        };

        // Missing snapshot -> hidden.
        assert!(!resolve_call_participant_moderation_permissions(
            None,
            Some("@admin:hs"),
            "@bob:hs",
            false
        )
        .has_any());

        // Regular member -> hidden.
        let regular_snap = RoomMembersSnapshot {
            members: vec![regular.clone(), creator.clone()],
            local_power_level: 0,
            kick_level: 50,
            redact_level: 50,
            power_levels_event_level: 100,
            call_member_level: 0,
            call_member_explicit: true,
            ..Default::default()
        };
        assert!(!resolve_call_participant_moderation_permissions(
            Some(&regular_snap),
            Some("@alice:hs"),
            "@bob:hs",
            false
        )
        .has_any());

        // Moderator (can_redact, cannot change PL) in non-DM room -> call-only disconnect only.
        let mod_snap = RoomMembersSnapshot {
            members: vec![regular.clone(), creator.clone()],
            local_power_level: 50,
            kick_level: 50,
            redact_level: 50,
            power_levels_event_level: 100,
            call_member_level: 0,
            call_member_explicit: true,
            ..Default::default()
        };
        let mod_non_dm = resolve_call_participant_moderation_permissions(
            Some(&mod_snap),
            Some("@mod:hs"),
            "@bob:hs",
            false,
        );
        assert!(mod_non_dm.can_disconnect);
        assert!(!mod_non_dm.can_mute_in_call);
        assert!(!mod_non_dm.can_unmute_in_call);

        // Admin in non-DM room -> call-only disconnect + mute in call; muted target shows unmute.
        let admin_snap = RoomMembersSnapshot {
            members: vec![regular.clone(), muted_regular.clone(), creator.clone()],
            local_power_level: 100,
            kick_level: 50,
            redact_level: 50,
            power_levels_event_level: 100,
            events_default: 0,
            users_default: 0,
            call_member_level: -1,
            call_member_explicit: true,
            ..Default::default()
        };
        let admin_non_dm = resolve_call_participant_moderation_permissions(
            Some(&admin_snap),
            Some("@admin:hs"),
            "@bob:hs",
            false,
        );
        assert!(admin_non_dm.can_disconnect);
        assert!(admin_non_dm.can_mute_in_call);
        assert!(!admin_non_dm.can_unmute_in_call);

        let admin_muted = resolve_call_participant_moderation_permissions(
            Some(&admin_snap),
            Some("@admin:hs"),
            "@muted:hs",
            false,
        );
        assert!(admin_muted.can_disconnect);
        assert!(!admin_muted.can_mute_in_call);
        assert!(admin_muted.can_unmute_in_call);

        // S4: 1:1 DM (`is_direct == true`) -> completely hidden even for PL 100 admin.
        assert!(!resolve_call_participant_moderation_permissions(
            Some(&admin_snap),
            Some("@admin:hs"),
            "@bob:hs",
            true
        )
        .has_any());
        assert!(!resolve_call_participant_moderation_permissions(
            Some(&admin_snap),
            Some("@admin:hs"),
            "@muted:hs",
            true
        )
        .has_any());

        // Room v12+ creator target -> completely hidden even for PL 100 admin.
        assert!(!resolve_call_participant_moderation_permissions(
            Some(&admin_snap),
            Some("@admin:hs"),
            "@creator:hs",
            false
        )
        .has_any());
    }

    #[test]
    fn signaling_only_zombie_moderator_disconnect_respects_permissions_hierarchy_creator_and_dm() {
        use ratrix_core::{
            AuthState, RoomItem, RoomKind, RoomMemberItem, RoomMemberMembership, RoomMemberRole,
            SessionMeta, PRIVILEGED_CREATOR_POWER_LEVEL,
        };
        use std::sync::Arc;

        let now_ms = 500_000;
        let zombie = RoomMemberItem {
            user_id: "@zombie:hs".to_owned(),
            display_name: "Zombie".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 0,
            role: RoomMemberRole::Member,
        };
        let peer_mod = RoomMemberItem {
            user_id: "@other_mod:hs".to_owned(),
            display_name: "Other Mod".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: 50,
            role: RoomMemberRole::Moderator,
        };
        let creator = RoomMemberItem {
            user_id: "@creator:hs".to_owned(),
            display_name: "Creator".to_owned(),
            avatar_url: None,
            membership: RoomMemberMembership::Joined,
            power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
            role: RoomMemberRole::Admin,
        };

        let mut app = AppState::empty_logged_out();
        app.auth = AuthState::LoggedIn(SessionMeta {
            homeserver_url: "https://hs".to_owned(),
            user_id: "@mod:hs".to_owned(),
            device_id: "MDEV".to_owned(),
            cross_signing_ready: true,
        });
        app.rooms = Arc::new(vec![
            RoomItem {
                id: "!voice:hs".to_owned(),
                space_id: "!sp:hs".to_owned(),
                name: "Voice".to_owned(),
                topic: String::new(),
                kind: RoomKind::Voice,
                is_direct: false,
                dm_peer_mxid: None,
                is_encrypted: false,
                is_invited: false,
                unread_count: 0,
                active_participants: 1,
                last_activity_ts: None,
            },
            RoomItem {
                id: "!dm:hs".to_owned(),
                space_id: "!sp:hs".to_owned(),
                name: "DM".to_owned(),
                topic: String::new(),
                kind: RoomKind::Text,
                is_direct: true,
                dm_peer_mxid: Some("@zombie:hs".to_owned()),
                is_encrypted: false,
                is_invited: false,
                unread_count: 0,
                active_participants: 1,
                last_activity_ts: None,
            },
        ]);
        app.active_call_members.insert(
            "!voice:hs".to_owned(),
            vec![ratrix_core::state::ActiveCallMember {
                user_id: "@zombie:hs".to_owned(),
                device_id: "ZDEV".to_owned(),
                created_ts_ms: 490_000,
                expires_ms: 120_000,
                display_name: Some("Zombie".to_owned()),
                avatar_url: None,
            }],
        );
        app.active_call_members.insert(
            "!dm:hs".to_owned(),
            vec![ratrix_core::state::ActiveCallMember {
                user_id: "@zombie:hs".to_owned(),
                device_id: "ZDEV".to_owned(),
                created_ts_ms: 490_000,
                expires_ms: 120_000,
                display_name: Some("Zombie".to_owned()),
                avatar_url: None,
            }],
        );

        // Local user is NOT joined to the call (`UiRtcState::default()` is Idle).
        let idle_rtc = UiRtcState::default();

        // 1. Before RoomMembersSnapshot is hydrated: non-DM allows opening (lazy FetchRoomMembers);
        //    DM and self are always denied.
        assert!(can_open_signaling_participant_moderation_popover(
            &app,
            "!voice:hs",
            "@zombie:hs"
        ));
        assert!(!can_moderate_signaling_participant_now(
            &app,
            "!voice:hs",
            "@zombie:hs"
        ));
        assert!(!can_open_signaling_participant_moderation_popover(
            &app,
            "!dm:hs",
            "@zombie:hs"
        ));
        assert!(!can_open_signaling_participant_moderation_popover(
            &app,
            "!voice:hs",
            "@mod:hs"
        ));

        // 2. Hydrate moderator snapshot (`can_redact`: PL 50 >= redact 50, outranks PL 0 zombie).
        let mod_snap = Arc::new(RoomMembersSnapshot {
            members: vec![zombie.clone(), peer_mod.clone(), creator.clone()],
            local_power_level: 50,
            kick_level: 50,
            redact_level: 50,
            power_levels_event_level: 100,
            call_member_level: 0,
            call_member_explicit: true,
            ..Default::default()
        });
        Arc::make_mut(&mut app.room_members).insert("!voice:hs".to_owned(), Arc::clone(&mod_snap));
        Arc::make_mut(&mut app.room_members).insert("!dm:hs".to_owned(), Arc::clone(&mod_snap));

        // Moderator CAN open popover & click [DISCONNECT] on signaling-only zombie while Idle.
        assert!(can_open_signaling_participant_moderation_popover(
            &app,
            "!voice:hs",
            "@zombie:hs"
        ));
        assert!(can_moderate_signaling_participant_now(
            &app,
            "!voice:hs",
            "@zombie:hs"
        ));
        let perms = resolve_call_participant_moderation_permissions(
            app.room_members_for("!voice:hs"),
            Some("@mod:hs"),
            "@zombie:hs",
            false,
        );
        assert!(perms.can_disconnect);

        // Hierarchy respected: equal-PL moderator cannot be disconnected.
        assert!(!can_open_signaling_participant_moderation_popover(
            &app,
            "!voice:hs",
            "@other_mod:hs"
        ));
        // Creator immunity respected: Room v12+ creator cannot be disconnected.
        assert!(!can_open_signaling_participant_moderation_popover(
            &app,
            "!voice:hs",
            "@creator:hs"
        ));
        // !room.is_direct respected: 1:1 DM is always blocked even with moderator PL.
        assert!(!can_open_signaling_participant_moderation_popover(
            &app,
            "!dm:hs",
            "@zombie:hs"
        ));

        // 3. Popover reconciliation keeps signaling popover open while Idle & zombie is present,
        //    and auto-closes immediately once zombie's call.member is redacted/removed.
        let mut pop = Some(ParticipantMixerPopoverState::signaling(
            "sig-@zombie:hs".to_owned(),
            "!voice:hs".to_owned(),
            "@zombie:hs".to_owned(),
            (120.0, 240.0),
        ));
        assert!(!reconcile_participant_mixer_popover_with_state(
            &mut pop,
            &app,
            &idle_rtc,
            Some("@mod:hs"),
            now_ms,
        ));
        assert!(pop.is_some());

        // Redacting / removing zombie from active_call_members closes the popover cleanly.
        app.active_call_members.remove("!voice:hs");
        assert!(reconcile_participant_mixer_popover_with_state(
            &mut pop,
            &app,
            &idle_rtc,
            Some("@mod:hs"),
            now_ms,
        ));
        assert!(pop.is_none());

        // 4. Regular user lacking `can_redact` (PL 0 < redact 50) is denied.
        let regular_snap = Arc::new(RoomMembersSnapshot {
            members: vec![zombie, peer_mod, creator],
            local_power_level: 0,
            kick_level: 50,
            redact_level: 50,
            power_levels_event_level: 100,
            call_member_level: 0,
            call_member_explicit: true,
            ..Default::default()
        });
        Arc::make_mut(&mut app.room_members).insert("!voice:hs".to_owned(), regular_snap);
        assert!(!can_open_signaling_participant_moderation_popover(
            &app,
            "!voice:hs",
            "@zombie:hs"
        ));
    }

    #[test]
    fn moderator_mute_and_unmute_dispatch_server_moderation_only_without_touching_local_mixer() {
        use ratrix_core::{RoomMemberItem, RoomMemberMembership, RoomMemberRole};

        let mut bob = make_participant("@bob:hs:BDEV", "@bob:hs", "Bob", true);
        bob.audio.voice_volume = 1.4;
        bob.audio.voice_muted = false;
        bob.audio.stream_volume = 0.7;
        bob.audio.stream_muted = true;
        let bob_before = bob.clone();

        let target_unmuted = RoomMemberItem {
            user_id: "@bob:hs".to_owned(),
            display_name: "Bob".to_owned(),
            avatar_url: None,
            power_level: 0,
            role: RoomMemberRole::Member,
            membership: RoomMemberMembership::Joined,
        };
        let target_server_muted = RoomMemberItem {
            power_level: -1,
            ..target_unmuted.clone()
        };

        let snap_unmuted = RoomMembersSnapshot {
            members: vec![target_unmuted],
            local_power_level: 100,
            kick_level: 50,
            redact_level: 50,
            power_levels_event_level: 100,
            events_default: 0,
            users_default: 0,
            call_member_level: 0,
            call_member_explicit: true,
            ..Default::default()
        };
        let snap_muted = RoomMembersSnapshot {
            members: vec![target_server_muted],
            call_member_level: -1,
            ..snap_unmuted.clone()
        };

        // Clicking [MUTE IN CALL] produces ONLY the Matrix server-moderation CoreCommand.
        let mute_cmd = build_call_moderation_mute_command(
            Some(&snap_unmuted),
            Some("@admin:hs"),
            "!voice:hs",
            "@bob:hs",
            false,
            true,
        );
        assert_eq!(
            mute_cmd,
            Some(CoreCommand::ModerateCallPowerLevel {
                room_id: "!voice:hs".to_owned(),
                user_id: "@bob:hs".to_owned(),
                action: CallPowerLevelModerationAction::MuteInCall,
            })
        );
        // Clicking [UNMUTE IN CALL] on an already unmuted member is rejected cleanly.
        assert_eq!(
            build_call_moderation_mute_command(
                Some(&snap_unmuted),
                Some("@admin:hs"),
                "!voice:hs",
                "@bob:hs",
                false,
                false,
            ),
            None
        );

        // Clicking [UNMUTE IN CALL] on a server-muted member produces ONLY UnmuteInCall.
        let unmute_cmd = build_call_moderation_mute_command(
            Some(&snap_muted),
            Some("@admin:hs"),
            "!voice:hs",
            "@bob:hs",
            false,
            false,
        );
        assert_eq!(
            unmute_cmd,
            Some(CoreCommand::ModerateCallPowerLevel {
                room_id: "!voice:hs".to_owned(),
                user_id: "@bob:hs".to_owned(),
                action: CallPowerLevelModerationAction::UnmuteInCall,
            })
        );

        // 1:1 DMs never emit server-moderation commands.
        assert_eq!(
            build_call_moderation_mute_command(
                Some(&snap_unmuted),
                Some("@admin:hs"),
                "!dm:hs",
                "@bob:hs",
                true,
                true,
            ),
            None
        );

        // Moderator's local per-user mixer mute & gain overrides remain 100% untouched.
        assert_eq!(bob, bob_before);
        assert!((bob.voice_gain() - 1.4).abs() < 1e-6);
        assert!(!bob.voice_locally_muted());
        assert!((bob.screenshare_audio_gain() - 0.7).abs() < 1e-6);
        assert!(bob.screenshare_audio_locally_muted());
    }
}
