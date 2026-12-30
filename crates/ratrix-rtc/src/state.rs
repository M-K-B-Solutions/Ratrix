//! Pure deterministic [`RtcState`] and state-machine reducers decoupled from LiveKit/Matrix I/O.

use std::collections::{BTreeMap, BTreeSet};

use ratrix_media::{
    HardwareCapabilities, ScreenshareAudioFilter, DEFAULT_SOUNDBOARD_MASTER_VOLUME,
};
use serde::{Deserialize, Serialize};

use crate::{
    encoder::{
        classify_screenshare_update, validate_screenshare_config, ResolvedScreensharePlan,
        ScreenshareUpdateKind,
    },
    mixer::{
        canonical_participant_volume_key, sanitize_participant_gain, AudioTrackRole,
        ParticipantAudioState, ParticipantVolumeOverride, MAX_PARTICIPANT_VOLUME_OVERRIDES,
    },
    protocol::{RtcEffect, RtcInternalEvent, RtcReduceOutcome},
    signalling::LivekitFocusSpec,
    soundboard::{validate_soundboard_volume, SoundboardPlayPayload},
    telemetry::CallTelemetry,
    voice::{VoiceInputMode, VoiceProfile},
};

/// Notice surfaced when another device of the same Matrix account takes over the active call.
pub const CALL_MOVED_TO_OTHER_DEVICE_NOTICE: &str = "Call moved to another device";

/// Warning surfaced when joining a room where the same Matrix account is already active on another device.
pub const CALL_ACTIVE_ON_OTHER_DEVICE_WARNING: &str =
    "Your account is already in this call on another device.";

/// Inline notice surfaced when a moderator mutes the local user via Matrix power levels mid-call.
pub const CALL_MUTED_BY_MODERATOR_NOTICE: &str =
    "You have been muted in this call by a room moderator.";

/// Inline notice surfaced when the local user's PL drops below `call.member` mid-call.
pub const CALL_DISCONNECTED_INSUFFICIENT_PL_NOTICE: &str =
    "Disconnected from call: your room permissions no longer allow joining voice calls.";

/// Inline notice surfaced when the local user attempts to join a call while `PL < call.member`.
pub const CALL_JOIN_BLOCKED_INSUFFICIENT_PL_NOTICE: &str =
    "Cannot join call: your room permissions do not allow joining voice calls.";

const PRIVILEGED_CREATOR_POWER_LEVEL: i64 = i64::MAX;

/// Pending confirmation payload when joining a call already active on another own device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallTakeoverPrompt {
    pub room_id: String,
    pub other_device_ids: Vec<String>,
    pub message: String,
}

/// Lifecycle state of the active MatrixRTC call.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallConnectionState {
    #[default]
    Idle,
    DiscoveringFocus,
    Joining,
    Connected,
    Reconnecting,
    Failed(String),
}

impl CallConnectionState {
    #[inline]
    pub const fn is_active(&self) -> bool {
        matches!(
            self,
            Self::DiscoveringFocus | Self::Joining | Self::Connected | Self::Reconnecting
        )
    }
}

/// Per-participant UI & audio routing snapshot inside [`RtcState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ParticipantState {
    pub participant_id: String,
    pub user_id: String,
    pub device_id: String,
    pub display_name: String,
    pub audio: ParticipantAudioState,
    pub voice_gain: f32,
    pub voice_locally_muted: bool,
    pub screenshare_audio_gain: f32,
    pub screenshare_audio_locally_muted: bool,
    pub is_speaking: bool,
    pub mic_muted_remotely: bool,
    pub has_screenshare_video: bool,
    #[serde(default)]
    pub screenshare_video_track_ids: Vec<String>,
    #[serde(default)]
    pub screenshare_video_subscribed: bool,
    pub has_screenshare_audio: bool,
    #[serde(default)]
    pub screenshare_audio_track_ids: Vec<String>,
    #[serde(default)]
    pub screenshare_audio_subscribed: bool,
    pub e2ee_key_installed: bool,
    pub soundboard_muted: bool,
    pub testing_mic: bool,
}

impl ParticipantState {
    /// Returns the primary published remote screenshare video track SID, if any.
    #[inline]
    pub fn published_video_track_id(&self) -> Option<&str> {
        self.screenshare_video_track_ids.first().map(String::as_str)
    }

    /// Applies a [`ParticipantVolumeOverride`] onto both `audio` and the direct per-stream fields.
    pub fn apply_volume_override(&mut self, ov: ParticipantVolumeOverride) {
        let clean = ov.sanitized();
        self.audio = ParticipantAudioState::from(clean);
        self.voice_gain = clean.voice_gain;
        self.voice_locally_muted = clean.voice_muted;
        self.screenshare_audio_gain = clean.screenshare_gain;
        self.screenshare_audio_locally_muted = clean.screenshare_muted;
    }
}

/// Maximum per-room remote departure timestamps retained in [`RtcState::remote_departed_at_ms`].
pub const MAX_REMOTE_DEPARTED_USERS: usize = 256;

/// Deterministic RTC call state owned by `RtcActor` and mirrored to `ratrix-ui` over `RtcEvent`.
#[derive(Debug, Clone, PartialEq)]
pub struct RtcState {
    pub connection: CallConnectionState,
    pub active_room_id: Option<String>,
    pub active_focus: Option<LivekitFocusSpec>,
    pub local_participant_id: Option<String>,
    pub mic_muted: bool,
    pub mic_force_muted_by_room: bool,
    pub deafened: bool,
    pub mic_muted_before_deafen: Option<bool>,
    pub call_join_blocked_rooms: BTreeSet<String>,
    /// Rooms where the local user is currently server-muted (`local_power_level < events_default`),
    /// persisted across idle/cold-join so `JoinCall` enforces `mic_force_muted_by_room` from frame 0.
    pub call_muted_rooms: BTreeSet<String>,
    pub voice_profile: VoiceProfile,
    pub voice_input_mode: VoiceInputMode,
    pub ptt_pressed: bool,
    pub active_screenshare: Option<ResolvedScreensharePlan>,
    pub local_screenshare_audio_active: bool,
    pub screenshare_audio_filter: ScreenshareAudioFilter,
    pub auto_watch_screenshares: bool,
    pub local_testing_mic: bool,
    pub participants: BTreeMap<String, ParticipantState>,
    /// Bounded map of `user_id -> disconnected_at_ms` recorded when LiveKit emits
    /// `ParticipantDisconnected` in the active call room so stale signaling-only
    /// `call.member` entries (`origin_server_ts <= disconnected_at_ms`) are suppressed.
    /// Cleared on call leave/room switch, LiveKit reconnect, or newer `call.member` event.
    pub remote_departed_at_ms: BTreeMap<String, u64>,
    pub participant_volume_overrides: BTreeMap<String, ParticipantVolumeOverride>,
    pub soundboard_master_volume: f32,
    pub soundboard_muted_users: BTreeSet<String>,
    pub telemetry: CallTelemetry,
    pub hardware: HardwareCapabilities,
    pub call_notice: Option<String>,
    pub pending_takeover_prompt: Option<CallTakeoverPrompt>,
    pub mic_unavailable_warning: Option<String>,
    pub last_error: Option<String>,
}

impl RtcState {
    pub fn new(hardware: HardwareCapabilities) -> Self {
        Self {
            connection: CallConnectionState::Idle,
            active_room_id: None,
            active_focus: None,
            local_participant_id: None,
            mic_muted: false,
            mic_force_muted_by_room: false,
            deafened: false,
            mic_muted_before_deafen: None,
            call_join_blocked_rooms: BTreeSet::new(),
            call_muted_rooms: BTreeSet::new(),
            voice_profile: VoiceProfile::default(),
            voice_input_mode: VoiceInputMode::default(),
            ptt_pressed: false,
            active_screenshare: None,
            local_screenshare_audio_active: false,
            screenshare_audio_filter: ScreenshareAudioFilter::default(),
            auto_watch_screenshares: true,
            local_testing_mic: false,
            participants: BTreeMap::new(),
            remote_departed_at_ms: BTreeMap::new(),
            participant_volume_overrides: BTreeMap::new(),
            soundboard_master_volume: DEFAULT_SOUNDBOARD_MASTER_VOLUME,
            soundboard_muted_users: BTreeSet::new(),
            telemetry: CallTelemetry::default(),
            hardware,
            call_notice: None,
            pending_takeover_prompt: None,
            mic_unavailable_warning: None,
            last_error: None,
        }
    }

    /// Resolves the canonical per-user volume key for `participant_or_user_id`.
    pub fn resolve_volume_key(&self, participant_or_user_id: &str) -> String {
        if let Some(p) = self.participants.get(participant_or_user_id) {
            if !p.user_id.trim().is_empty() {
                return canonical_participant_volume_key(&p.user_id);
            }
        }
        canonical_participant_volume_key(participant_or_user_id)
    }

    /// Returns the stored [`ParticipantVolumeOverride`] for `participant_or_user_id`, or defaults.
    pub fn volume_override_for_identity(
        &self,
        participant_or_user_id: &str,
    ) -> ParticipantVolumeOverride {
        let key = self.resolve_volume_key(participant_or_user_id);
        self.participant_volume_overrides
            .get(&key)
            .or_else(|| {
                self.participant_volume_overrides
                    .get(participant_or_user_id)
            })
            .copied()
            .unwrap_or_default()
            .sanitized()
    }

    pub fn update_hardware_capabilities(&mut self, hardware: HardwareCapabilities) {
        self.hardware = hardware;
    }

    /// Returns `true` when outbound microphone transmission must be suppressed:
    /// local mute, local deafen, OR room/moderator server-mute (`mic_force_muted_by_room`).
    #[inline]
    pub const fn effective_mic_muted(&self) -> bool {
        self.mic_muted || self.deafened || self.mic_force_muted_by_room
    }

    /// Pure command reducer: validates commands and returns state changes + declarative effects.
    pub fn reduce_command(&mut self, cmd: crate::protocol::RtcCommand) -> RtcReduceOutcome {
        use crate::protocol::RtcCommand;

        match cmd {
            RtcCommand::JoinCall { room_id } => self.reduce_join_call(room_id, false),
            RtcCommand::ForceJoinCall { room_id } => self.reduce_join_call(room_id, true),
            RtcCommand::CancelTakeoverPrompt => {
                if self.pending_takeover_prompt.take().is_some() {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcCommand::DismissCallNotice => {
                if self.call_notice.take().is_some() {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcCommand::LeaveCall => {
                let cleared_notice = self.call_notice.take().is_some();
                let cleared_prompt = self.pending_takeover_prompt.take().is_some();
                if !self.connection.is_active() && self.active_room_id.is_none() {
                    if cleared_notice || cleared_prompt {
                        return RtcReduceOutcome::changed();
                    }
                    return RtcReduceOutcome::noop();
                }
                self.reset_to_idle();
                RtcReduceOutcome::with_effect(true, RtcEffect::LeaveRoomCall)
            }
            RtcCommand::SetMicMuted(muted) => {
                if !muted && self.deafened {
                    self.mic_muted = false;
                    self.deafened = false;
                    self.mic_muted_before_deafen = None;
                    return RtcReduceOutcome {
                        state_changed: true,
                        effects: vec![
                            RtcEffect::ApplyLocalMuteDeafen {
                                mic_muted: self.mic_muted,
                                deafened: self.deafened,
                                server_muted: self.mic_force_muted_by_room,
                            },
                            RtcEffect::SyncPlaybackMixerState,
                        ],
                        edge_events: Vec::new(),
                    };
                }
                if self.mic_muted == muted {
                    return RtcReduceOutcome::noop();
                }
                self.mic_muted = muted;
                RtcReduceOutcome::with_effect(
                    true,
                    RtcEffect::ApplyLocalMuteDeafen {
                        mic_muted: self.mic_muted,
                        deafened: self.deafened,
                        server_muted: self.mic_force_muted_by_room,
                    },
                )
            }
            RtcCommand::SetDeafened(deafened) => {
                if self.deafened == deafened {
                    return RtcReduceOutcome::noop();
                }
                if deafened {
                    self.mic_muted_before_deafen = Some(self.mic_muted);
                    self.deafened = true;
                    self.mic_muted = true;
                    self.ptt_pressed = false;
                } else {
                    self.deafened = false;
                    self.mic_muted = self.mic_muted_before_deafen.take().unwrap_or(false);
                }
                RtcReduceOutcome {
                    state_changed: true,
                    effects: vec![
                        RtcEffect::ApplyLocalMuteDeafen {
                            mic_muted: self.mic_muted,
                            deafened: self.deafened,
                            server_muted: self.mic_force_muted_by_room,
                        },
                        RtcEffect::SyncPlaybackMixerState,
                    ],
                    edge_events: Vec::new(),
                }
            }
            RtcCommand::SetVoiceProfile(profile) => {
                if self.voice_profile == profile {
                    return RtcReduceOutcome::noop();
                }
                self.voice_profile = profile;
                if self.connection.is_active() {
                    RtcReduceOutcome::with_effect(
                        true,
                        RtcEffect::UpdateMicrophoneProcessing { profile },
                    )
                } else {
                    RtcReduceOutcome::changed()
                }
            }
            RtcCommand::SetVoiceInputMode(mode) => {
                if let Err(err) = mode.validate() {
                    return self.fail_validation("voice_input_mode", err.to_string());
                }
                if self.voice_input_mode == mode {
                    return RtcReduceOutcome::noop();
                }
                self.voice_input_mode = mode;
                if !matches!(mode, VoiceInputMode::PushToTalk { .. }) {
                    self.ptt_pressed = false;
                }
                RtcReduceOutcome::with_effect(true, RtcEffect::UpdateVoiceInputMode { mode })
            }
            RtcCommand::SetAudioInputDevice(device) => {
                if self.connection.is_active() {
                    RtcReduceOutcome::with_effect(
                        false,
                        RtcEffect::RebindAudioInputDevice { device },
                    )
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcCommand::SetAudioOutputDevice(device) => {
                if self.connection.is_active() {
                    RtcReduceOutcome::with_effect(
                        false,
                        RtcEffect::RebindAudioOutputDevice { device },
                    )
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcCommand::SetPttPressed(pressed) => {
                if pressed && self.mic_force_muted_by_room {
                    return RtcReduceOutcome::noop();
                }
                if self.ptt_pressed == pressed {
                    return RtcReduceOutcome::noop();
                }
                self.ptt_pressed = pressed;
                RtcReduceOutcome::with_effect(true, RtcEffect::SetPttGate { pressed })
            }
            RtcCommand::StartScreenshare(cfg) => {
                if self.connection != CallConnectionState::Connected {
                    return self.fail_validation(
                        "screenshare",
                        "cannot start screenshare while call is not connected",
                    );
                }
                match validate_screenshare_config(&cfg, &self.hardware) {
                    Ok(mut plan) => {
                        plan.config.audio_filter.sanitize_in_place();
                        let restart = self.active_screenshare.is_some();
                        self.screenshare_audio_filter = plan.config.audio_filter.clone();
                        self.active_screenshare = Some(plan.clone());
                        self.local_screenshare_audio_active = false;
                        RtcReduceOutcome::with_effect(
                            true,
                            RtcEffect::StartOrUpdateScreenshare {
                                plan: Box::new(plan),
                                restart,
                            },
                        )
                    }
                    Err(err) => self.fail_validation("screenshare", err.to_string()),
                }
            }
            RtcCommand::UpdateScreenshare(cfg) => {
                let Some(current_plan) = self.active_screenshare.as_ref() else {
                    return self.fail_validation("screenshare", "no active screenshare to update");
                };
                let prev_filter = current_plan.config.audio_filter.sanitized();
                match validate_screenshare_config(&cfg, &self.hardware) {
                    Ok(mut plan) => {
                        plan.config.audio_filter.sanitize_in_place();
                        match classify_screenshare_update(current_plan, &plan) {
                            ScreenshareUpdateKind::LiveResolutionOrFpsOnly => {
                                let resolution = plan.config.resolution;
                                let fps = plan.config.fps;
                                let next_filter = plan.config.audio_filter.clone();
                                let prev_dual = current_plan.config.dual_share.clone();
                                let next_dual = plan.config.dual_share.clone();
                                self.screenshare_audio_filter = next_filter.clone();
                                self.active_screenshare = Some(plan);
                                let mut effects = vec![RtcEffect::UpdateScreenshareVideoParams {
                                    resolution,
                                    fps,
                                }];
                                if next_filter != prev_filter {
                                    effects
                                        .push(RtcEffect::UpdateScreenshareAudioFilter(next_filter));
                                }
                                if next_dual.enabled
                                    && (next_dual.layout != prev_dual.layout
                                        || next_dual.focus_mode != prev_dual.focus_mode
                                        || next_dual.swapped != prev_dual.swapped)
                                {
                                    effects.push(RtcEffect::UpdateDualShareCompositor {
                                        layout: next_dual.layout,
                                        focus_mode: next_dual.focus_mode,
                                        swapped: next_dual.swapped,
                                    });
                                }
                                RtcReduceOutcome {
                                    state_changed: true,
                                    effects,
                                    edge_events: Vec::new(),
                                }
                            }
                            ScreenshareUpdateKind::LiveAudioFilterOnly => {
                                let next_filter = plan.config.audio_filter.clone();
                                self.screenshare_audio_filter = next_filter.clone();
                                self.active_screenshare = Some(plan);
                                RtcReduceOutcome::with_effect(
                                    true,
                                    RtcEffect::UpdateScreenshareAudioFilter(next_filter),
                                )
                            }
                            ScreenshareUpdateKind::LiveDualLayoutOnly => {
                                let layout = plan.config.dual_share.layout;
                                let focus_mode = plan.config.dual_share.focus_mode;
                                let swapped = plan.config.dual_share.swapped;
                                // Preserve live slot health statuses already observed by compositor.
                                if let Some(cur) = self.active_screenshare.as_ref() {
                                    plan.config.dual_share.slot_a_status =
                                        cur.config.dual_share.slot_a_status;
                                    plan.config.dual_share.slot_b_status =
                                        cur.config.dual_share.slot_b_status;
                                }
                                self.active_screenshare = Some(plan);
                                RtcReduceOutcome::with_effect(
                                    true,
                                    RtcEffect::UpdateDualShareCompositor {
                                        layout,
                                        focus_mode,
                                        swapped,
                                    },
                                )
                            }
                            ScreenshareUpdateKind::RequiresRestart => {
                                self.screenshare_audio_filter = plan.config.audio_filter.clone();
                                self.active_screenshare = Some(plan.clone());
                                self.local_screenshare_audio_active = false;
                                RtcReduceOutcome::with_effect(
                                    true,
                                    RtcEffect::StartOrUpdateScreenshare {
                                        plan: Box::new(plan),
                                        restart: true,
                                    },
                                )
                            }
                        }
                    }
                    Err(err) => self.fail_validation("screenshare", err.to_string()),
                }
            }
            RtcCommand::StopScreenshare => {
                let was_audio_active = self.local_screenshare_audio_active;
                self.local_screenshare_audio_active = false;
                if self.active_screenshare.take().is_some() || was_audio_active {
                    self.clear_video_telemetry();
                    RtcReduceOutcome::with_effect(true, RtcEffect::StopScreenshare)
                } else if self.connection.is_active() {
                    RtcReduceOutcome::with_effect(false, RtcEffect::StopScreenshare)
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcCommand::SetScreenshareAudioEnabled { enabled } => {
                if self.active_screenshare.is_none() {
                    return self.fail_validation(
                        "screenshare_audio",
                        "cannot toggle screenshare audio while no screenshare is active",
                    );
                }
                if !enabled {
                    let already_off = !self.local_screenshare_audio_active
                        && self
                            .active_screenshare
                            .as_ref()
                            .is_some_and(|p| !p.config.include_system_audio);
                    if already_off {
                        return RtcReduceOutcome::noop();
                    }
                    self.local_screenshare_audio_active = false;
                    if let Some(plan) = self.active_screenshare.as_mut() {
                        plan.config.include_system_audio = false;
                    }
                    RtcReduceOutcome::with_effect(
                        true,
                        RtcEffect::SetScreenshareAudioEnabled { enabled: false },
                    )
                } else {
                    if self.local_screenshare_audio_active {
                        return RtcReduceOutcome::noop();
                    }
                    RtcReduceOutcome::with_effect(
                        false,
                        RtcEffect::SetScreenshareAudioEnabled { enabled: true },
                    )
                }
            }
            RtcCommand::UpdateScreenshareAudioFilter(filter) => {
                let sanitized = filter.sanitized();
                let plan_filter_differs = self
                    .active_screenshare
                    .as_ref()
                    .is_some_and(|p| p.config.audio_filter != sanitized);
                let state_differs = self.screenshare_audio_filter != sanitized;
                if !state_differs && !plan_filter_differs {
                    return RtcReduceOutcome::noop();
                }
                self.screenshare_audio_filter = sanitized.clone();
                if let Some(plan) = self.active_screenshare.as_mut() {
                    plan.config.audio_filter = sanitized.clone();
                    RtcReduceOutcome::with_effect(
                        true,
                        RtcEffect::UpdateScreenshareAudioFilter(sanitized),
                    )
                } else {
                    RtcReduceOutcome::changed()
                }
            }
            RtcCommand::UpdateDualShareLayout(layout) => {
                let Some(plan) = self.active_screenshare.as_mut() else {
                    return RtcReduceOutcome::noop();
                };
                if !plan.config.dual_share.enabled {
                    return RtcReduceOutcome::noop();
                }
                if plan.config.dual_share.layout == layout
                    && plan.config.dual_share.focus_mode
                        == ratrix_media::DualShareFocusMode::Composite
                {
                    return RtcReduceOutcome::noop();
                }
                plan.config.dual_share.layout = layout;
                // Selecting a split/PiP layout exits Solo override cleanly.
                plan.config.dual_share.focus_mode = ratrix_media::DualShareFocusMode::Composite;
                let focus_mode = plan.config.dual_share.focus_mode;
                let swapped = plan.config.dual_share.swapped;
                RtcReduceOutcome::with_effect(
                    true,
                    RtcEffect::UpdateDualShareCompositor {
                        layout,
                        focus_mode,
                        swapped,
                    },
                )
            }
            RtcCommand::SwapDualShareSlots => {
                let Some(plan) = self.active_screenshare.as_mut() else {
                    return RtcReduceOutcome::noop();
                };
                if !plan.config.dual_share.enabled {
                    return RtcReduceOutcome::noop();
                }
                plan.config.dual_share.swapped = !plan.config.dual_share.swapped;
                let layout = plan.config.dual_share.layout;
                let focus_mode = plan.config.dual_share.focus_mode;
                let swapped = plan.config.dual_share.swapped;
                RtcReduceOutcome::with_effect(
                    true,
                    RtcEffect::UpdateDualShareCompositor {
                        layout,
                        focus_mode,
                        swapped,
                    },
                )
            }
            RtcCommand::SetDualShareSolo(focus_mode) => {
                let Some(plan) = self.active_screenshare.as_mut() else {
                    return RtcReduceOutcome::noop();
                };
                if !plan.config.dual_share.enabled {
                    return RtcReduceOutcome::noop();
                }
                if plan.config.dual_share.focus_mode == focus_mode {
                    return RtcReduceOutcome::noop();
                }
                plan.config.dual_share.focus_mode = focus_mode;
                let layout = plan.config.dual_share.layout;
                let swapped = plan.config.dual_share.swapped;
                RtcReduceOutcome::with_effect(
                    true,
                    RtcEffect::UpdateDualShareCompositor {
                        layout,
                        focus_mode,
                        swapped,
                    },
                )
            }
            RtcCommand::ReplaceDualShareSlot {
                slot,
                target_id,
                label,
            } => {
                let Some(plan) = self.active_screenshare.as_ref() else {
                    return RtcReduceOutcome::noop();
                };
                if !plan.config.dual_share.enabled {
                    return RtcReduceOutcome::noop();
                }
                RtcReduceOutcome::with_effect(
                    false,
                    RtcEffect::ReplaceDualShareSlot {
                        slot,
                        target_id,
                        label,
                    },
                )
            }
            RtcCommand::SetLocalScreensharePreviewEnabled(enabled) => {
                RtcReduceOutcome::with_effect(
                    false,
                    RtcEffect::SetLocalScreensharePreviewEnabled(enabled),
                )
            }
            RtcCommand::SetTrayVideoPaused(paused) => {
                RtcReduceOutcome::with_effect(false, RtcEffect::SetTrayVideoPaused(paused))
            }
            RtcCommand::TrimForTray => RtcReduceOutcome::with_effect(false, RtcEffect::TrimForTray),
            RtcCommand::SetRemoteScreenshareWatching {
                participant_id,
                video_track_id,
                subscribed,
            } => {
                if participant_id.trim().is_empty() {
                    return RtcReduceOutcome::noop();
                }
                RtcReduceOutcome::with_effect(
                    false,
                    RtcEffect::SetRemoteScreenshareWatching {
                        participant_id,
                        video_track_id,
                        subscribed,
                    },
                )
            }
            RtcCommand::UpdateRemoteVideoViewport {
                participant_id,
                track_id,
                visible,
                width,
                height,
            } => {
                if !self.connection.is_active()
                    || participant_id.trim().is_empty()
                    || track_id.trim().is_empty()
                {
                    return RtcReduceOutcome::noop();
                }
                RtcReduceOutcome::with_effect(
                    false,
                    RtcEffect::UpdateRemoteVideoViewport {
                        participant_id,
                        track_id,
                        visible,
                        width,
                        height,
                    },
                )
            }
            RtcCommand::SetAutoWatchScreenshares(enabled) => {
                let changed = self.auto_watch_screenshares != enabled;
                self.auto_watch_screenshares = enabled;
                if changed {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcCommand::SetMicMeterStreaming(_) => RtcReduceOutcome::noop(),
            RtcCommand::SetMicTestingState { active, loopback } => {
                let effective_active = active && self.connection.is_active();
                let effective_loopback = effective_active && loopback;
                let changed = self.local_testing_mic != effective_active;
                self.local_testing_mic = effective_active;
                RtcReduceOutcome::with_effect(
                    changed,
                    RtcEffect::ApplyMicTestingState {
                        active: effective_active,
                        loopback: effective_loopback,
                    },
                )
            }
            RtcCommand::SetParticipantVoiceVolume {
                participant_id,
                volume,
            } => self.update_participant_stream_volume(
                &participant_id,
                AudioTrackRole::Voice,
                volume,
            ),
            RtcCommand::SetParticipantVoiceMuted {
                participant_id,
                muted,
            } => {
                self.update_participant_stream_muted(&participant_id, AudioTrackRole::Voice, muted)
            }
            RtcCommand::SetParticipantStreamVolume {
                participant_id,
                stream,
                gain,
            } => self.update_participant_stream_volume(&participant_id, stream, gain),
            RtcCommand::SetParticipantStreamMuted {
                participant_id,
                stream,
                muted,
            } => self.update_participant_stream_muted(&participant_id, stream, muted),
            RtcCommand::ResetParticipantVolumes { participant_id } => {
                self.reset_participant_volumes(&participant_id)
            }
            RtcCommand::HydrateParticipantVolumes { overrides } => {
                self.hydrate_participant_volumes(overrides)
            }
            RtcCommand::PlaySoundboardClip { url, shortcode } => {
                if self.connection != CallConnectionState::Connected {
                    return self.fail_validation(
                        "soundboard",
                        "join a connected voice call before playing soundboard clips",
                    );
                }
                match SoundboardPlayPayload::new(url, shortcode) {
                    Ok(payload) => RtcReduceOutcome::with_effect(
                        false,
                        RtcEffect::PublishSoundboardPlay { payload },
                    ),
                    Err(err) => self.fail_validation("soundboard", err.to_string()),
                }
            }
            RtcCommand::SetSoundboardMasterVolume(volume) => {
                match validate_soundboard_volume(volume) {
                    Ok(valid) => {
                        if (self.soundboard_master_volume - valid).abs() < 1e-6 {
                            return RtcReduceOutcome::noop();
                        }
                        self.soundboard_master_volume = valid;
                        RtcReduceOutcome::changed()
                    }
                    Err(err) => self.fail_validation("soundboard", err.to_string()),
                }
            }
            RtcCommand::SetParticipantSoundboardMuted { user_id, muted } => {
                let trimmed = user_id.trim();
                if trimmed.is_empty() {
                    return RtcReduceOutcome::noop();
                }
                let changed = if muted {
                    self.soundboard_muted_users.insert(trimmed.to_owned())
                } else {
                    self.soundboard_muted_users.remove(trimmed)
                };
                for p in self.participants.values_mut() {
                    if p.user_id == trimmed || p.participant_id == trimmed {
                        p.soundboard_muted = muted;
                    }
                }
                if changed {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcCommand::DismissError => {
                if self.last_error.is_none()
                    && !matches!(self.connection, CallConnectionState::Failed(_))
                {
                    return RtcReduceOutcome::noop();
                }
                self.last_error = None;
                if matches!(self.connection, CallConnectionState::Failed(_)) {
                    self.connection = CallConnectionState::Idle;
                }
                RtcReduceOutcome::changed()
            }
            RtcCommand::UpdateHardwareCapabilities(hardware) => {
                // Internal capability refresh: affects future validation only, nothing to render.
                self.update_hardware_capabilities(hardware);
                RtcReduceOutcome::noop()
            }
            RtcCommand::EnforceRoomModeration(ev) => self.reduce_room_moderation(ev),
            RtcCommand::Shutdown => {
                self.call_notice = None;
                self.pending_takeover_prompt = None;
                self.reset_to_idle();
                RtcReduceOutcome::with_effect(true, RtcEffect::ShutdownActor)
            }
        }
    }

    /// Pure internal event reducer driven by async MatrixRTC / LiveKit workers.
    pub fn reduce_internal_event(&mut self, event: RtcInternalEvent) -> RtcReduceOutcome {
        match event {
            RtcInternalEvent::FocusDiscovered { room_id, focus } => {
                if self.active_room_id.as_deref() != Some(room_id.as_str()) {
                    return RtcReduceOutcome::noop();
                }
                self.active_focus = Some(focus);
                self.connection = CallConnectionState::Joining;
                RtcReduceOutcome::changed()
            }
            RtcInternalEvent::TransportConnected {
                room_id,
                local_participant_id,
                e2ee_status,
            } => {
                if self.active_room_id.as_deref() != Some(room_id.as_str()) {
                    return RtcReduceOutcome::noop();
                }
                self.connection = CallConnectionState::Connected;
                self.local_participant_id = Some(local_participant_id);
                self.telemetry.e2ee_status = e2ee_status;
                RtcReduceOutcome::changed()
            }
            RtcInternalEvent::TransportReconnecting => {
                if self.connection.is_active() {
                    self.connection = CallConnectionState::Reconnecting;
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcInternalEvent::TransportReconnected => {
                if self.connection == CallConnectionState::Reconnecting {
                    self.connection = CallConnectionState::Connected;
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcInternalEvent::TransportDisconnected { reason } => {
                if !self.connection.is_active() {
                    return RtcReduceOutcome::noop();
                }
                self.reset_to_idle();
                if let Some(msg) = reason {
                    self.connection = CallConnectionState::Failed(msg.clone());
                    self.last_error = Some(msg);
                }
                RtcReduceOutcome::changed()
            }
            RtcInternalEvent::MatrixMembersUpdated(members) => {
                if self.remote_departed_at_ms.is_empty() {
                    return RtcReduceOutcome::noop();
                }
                let mut cleared = false;
                for m in &members {
                    if let Some(&dep_ts) = self.remote_departed_at_ms.get(&m.user_id) {
                        if m.created_ts_ms > dep_ts {
                            self.remote_departed_at_ms.remove(&m.user_id);
                            cleared = true;
                        }
                    }
                }
                if cleared {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcInternalEvent::RemoteParticipantConnected {
                participant_id,
                user_id,
                device_id,
                display_name,
            } => {
                if !user_id.trim().is_empty() {
                    self.remote_departed_at_ms.remove(&user_id);
                }
                let soundboard_muted = self.soundboard_muted_users.contains(&user_id)
                    || self.soundboard_muted_users.contains(&participant_id);
                let vol_key = if !user_id.trim().is_empty() {
                    canonical_participant_volume_key(&user_id)
                } else {
                    canonical_participant_volume_key(&participant_id)
                };
                let ov = self
                    .participant_volume_overrides
                    .get(&vol_key)
                    .or_else(|| self.participant_volume_overrides.get(&participant_id))
                    .copied()
                    .unwrap_or_default()
                    .sanitized();
                let entry = self
                    .participants
                    .entry(participant_id.clone())
                    .or_insert_with(|| ParticipantState {
                        participant_id,
                        user_id: user_id.clone(),
                        device_id,
                        display_name: display_name.unwrap_or_else(|| user_id.clone()),
                        audio: ParticipantAudioState::from(ov),
                        voice_gain: ov.voice_gain,
                        voice_locally_muted: ov.voice_muted,
                        screenshare_audio_gain: ov.screenshare_gain,
                        screenshare_audio_locally_muted: ov.screenshare_muted,
                        is_speaking: false,
                        mic_muted_remotely: false,
                        has_screenshare_video: false,
                        screenshare_video_track_ids: Vec::new(),
                        screenshare_video_subscribed: false,
                        has_screenshare_audio: false,
                        screenshare_audio_track_ids: Vec::new(),
                        screenshare_audio_subscribed: false,
                        e2ee_key_installed: false,
                        soundboard_muted,
                        testing_mic: false,
                    });
                entry.apply_volume_override(ov);
                RtcReduceOutcome::with_effect(true, RtcEffect::SyncPlaybackMixerState)
            }
            RtcInternalEvent::RemoteParticipantDisconnected {
                participant_id,
                user_id,
                disconnected_at_ms,
            } => {
                let removed = self.participants.remove(&participant_id);
                let effective_uid = removed
                    .as_ref()
                    .map(|p| p.user_id.as_str())
                    .filter(|u| !u.trim().is_empty())
                    .or_else(|| user_id.as_deref().filter(|u| !u.trim().is_empty()))
                    .map(str::to_owned);
                let is_local =
                    self.local_participant_id.as_deref() == Some(participant_id.as_str());
                let mut departed_changed = false;
                if !is_local {
                    if let Some(uid) = effective_uid {
                        let still_present = self.participants.values().any(|p| p.user_id == uid);
                        if !still_present {
                            if self.remote_departed_at_ms.len() >= MAX_REMOTE_DEPARTED_USERS
                                && !self.remote_departed_at_ms.contains_key(&uid)
                            {
                                if let Some(oldest_key) = self
                                    .remote_departed_at_ms
                                    .iter()
                                    .min_by_key(|(_, &ts)| ts)
                                    .map(|(k, _)| k.clone())
                                {
                                    self.remote_departed_at_ms.remove(&oldest_key);
                                }
                            }
                            let prev = self.remote_departed_at_ms.insert(uid, disconnected_at_ms);
                            departed_changed = prev != Some(disconnected_at_ms);
                        }
                    }
                }
                if removed.is_some() {
                    RtcReduceOutcome::with_effect(true, RtcEffect::SyncPlaybackMixerState)
                } else if departed_changed {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcInternalEvent::RemoteMicTestState {
                participant_id,
                testing_mic,
            } => {
                if let Some(p) = self.participants.get_mut(&participant_id) {
                    if p.testing_mic != testing_mic {
                        p.testing_mic = testing_mic;
                        return RtcReduceOutcome::changed();
                    }
                }
                RtcReduceOutcome::noop()
            }
            RtcInternalEvent::RemoteScreenshareVideoState {
                participant_id,
                active,
            } => {
                if let Some(p) = self.participants.get_mut(&participant_id) {
                    if p.has_screenshare_video != active || p.screenshare_video_subscribed != active
                    {
                        p.has_screenshare_video = active;
                        p.screenshare_video_subscribed = active;
                        return RtcReduceOutcome::changed();
                    }
                }
                RtcReduceOutcome::noop()
            }
            RtcInternalEvent::RemoteScreenshareVideoPublicationState {
                participant_id,
                track_ids,
                subscribed,
            } => {
                if let Some(p) = self.participants.get_mut(&participant_id) {
                    let has_video = !track_ids.is_empty();
                    let effective_subscribed = has_video && subscribed;
                    if p.has_screenshare_video != has_video
                        || p.screenshare_video_track_ids != track_ids
                        || p.screenshare_video_subscribed != effective_subscribed
                    {
                        p.has_screenshare_video = has_video;
                        p.screenshare_video_track_ids = track_ids;
                        p.screenshare_video_subscribed = effective_subscribed;
                        return RtcReduceOutcome::changed();
                    }
                }
                RtcReduceOutcome::noop()
            }
            RtcInternalEvent::RemoteScreenshareAudioPublicationState {
                participant_id,
                track_ids,
                subscribed,
            } => {
                if let Some(p) = self.participants.get_mut(&participant_id) {
                    let has_audio = !track_ids.is_empty();
                    let effective_subscribed = has_audio && subscribed;
                    if p.has_screenshare_audio != has_audio
                        || p.screenshare_audio_track_ids != track_ids
                        || p.screenshare_audio_subscribed != effective_subscribed
                    {
                        p.has_screenshare_audio = has_audio;
                        p.screenshare_audio_track_ids = track_ids;
                        p.screenshare_audio_subscribed = effective_subscribed;
                        return RtcReduceOutcome::changed();
                    }
                }
                RtcReduceOutcome::noop()
            }
            RtcInternalEvent::RemoteScreenshareAudioState {
                participant_id,
                active,
            } => {
                if let Some(p) = self.participants.get_mut(&participant_id) {
                    if p.has_screenshare_audio != active || p.screenshare_audio_subscribed != active
                    {
                        p.has_screenshare_audio = active;
                        p.screenshare_audio_subscribed = active;
                        return RtcReduceOutcome::changed();
                    }
                }
                RtcReduceOutcome::noop()
            }
            RtcInternalEvent::LocalScreenshareAudioState { active } => {
                if self.active_screenshare.is_none() && active {
                    return RtcReduceOutcome::noop();
                }
                let mut changed = self.local_screenshare_audio_active != active;
                self.local_screenshare_audio_active = active;
                if let Some(plan) = self.active_screenshare.as_mut() {
                    if plan.config.include_system_audio != active {
                        plan.config.include_system_audio = active;
                        changed = true;
                    }
                }
                if changed {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcInternalEvent::ScreensharePlanResolved { plan } => {
                if self.active_screenshare.as_ref() == Some(&plan) {
                    return RtcReduceOutcome::noop();
                }
                if self.active_screenshare.is_some() {
                    self.active_screenshare = Some(plan);
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcInternalEvent::DualShareSlotStatusUpdated { slot_a, slot_b } => {
                let Some(plan) = self.active_screenshare.as_mut() else {
                    return RtcReduceOutcome::noop();
                };
                if !plan.config.dual_share.enabled
                    || (plan.config.dual_share.slot_a_status == slot_a
                        && plan.config.dual_share.slot_b_status == slot_b)
                {
                    return RtcReduceOutcome::noop();
                }
                plan.config.dual_share.slot_a_status = slot_a;
                plan.config.dual_share.slot_b_status = slot_b;
                RtcReduceOutcome::changed()
            }
            RtcInternalEvent::DualShareSlotReplaced {
                slot,
                target_id,
                label,
            } => {
                let Some(plan) = self.active_screenshare.as_mut() else {
                    return RtcReduceOutcome::noop();
                };
                if !plan.config.dual_share.enabled {
                    return RtcReduceOutcome::noop();
                }
                match slot {
                    ratrix_media::DualShareSlot::SlotA => {
                        plan.config.dual_share.slot_a_target_id = target_id;
                        if label.is_some() {
                            plan.config.dual_share.slot_a_label = label;
                        }
                        plan.config.dual_share.slot_a_status =
                            ratrix_media::DualShareSlotStatus::Waiting;
                    }
                    ratrix_media::DualShareSlot::SlotB => {
                        plan.config.dual_share.slot_b_target_id = target_id;
                        if label.is_some() {
                            plan.config.dual_share.slot_b_label = label;
                        }
                        plan.config.dual_share.slot_b_status =
                            ratrix_media::DualShareSlotStatus::Waiting;
                    }
                }
                RtcReduceOutcome::changed()
            }
            RtcInternalEvent::RemoteParticipantSpeaking {
                participant_id,
                speaking,
            } => {
                if let Some(p) = self.participants.get_mut(&participant_id) {
                    if p.is_speaking != speaking {
                        p.is_speaking = speaking;
                        return RtcReduceOutcome::changed();
                    }
                }
                RtcReduceOutcome::noop()
            }
            RtcInternalEvent::RemoteParticipantMicMuted {
                participant_id,
                muted,
            } => {
                if let Some(p) = self.participants.get_mut(&participant_id) {
                    if p.mic_muted_remotely != muted {
                        p.mic_muted_remotely = muted;
                        return RtcReduceOutcome::changed();
                    }
                }
                RtcReduceOutcome::noop()
            }
            RtcInternalEvent::E2eeStatusUpdated {
                status,
                verified_peers,
            } => {
                let mut changed = self.telemetry.e2ee_status != status;
                self.telemetry.e2ee_status = status;
                for p in self.participants.values_mut() {
                    let installed = verified_peers
                        .iter()
                        .any(|(u, d)| u == &p.user_id && d == &p.device_id);
                    if p.e2ee_key_installed != installed {
                        p.e2ee_key_installed = installed;
                        changed = true;
                    }
                }
                if changed {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
            RtcInternalEvent::TelemetryUpdated(telemetry) => {
                self.telemetry = telemetry;
                RtcReduceOutcome::noop()
            }
            RtcInternalEvent::PttStateChanged(pressed) => {
                let effective = pressed && !self.deafened && !self.mic_force_muted_by_room;
                if self.ptt_pressed == effective {
                    return RtcReduceOutcome::noop();
                }
                self.ptt_pressed = effective;
                RtcReduceOutcome::changed()
            }
            RtcInternalEvent::ScreenshareFailed { message } => {
                self.active_screenshare = None;
                self.local_screenshare_audio_active = false;
                self.clear_video_telemetry();
                self.last_error = Some(message.clone());
                RtcReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![("screenshare".to_owned(), message)],
                }
            }
            RtcInternalEvent::CallTakeoverConfirmationRequired {
                room_id,
                other_device_ids,
                message,
            } => {
                self.reset_to_idle();
                self.last_error = None;
                self.pending_takeover_prompt = Some(CallTakeoverPrompt {
                    room_id,
                    other_device_ids,
                    message,
                });
                RtcReduceOutcome::changed()
            }
            RtcInternalEvent::CallYieldedToOtherDevice { message, .. } => {
                self.reset_to_idle();
                self.last_error = None;
                self.pending_takeover_prompt = None;
                self.call_notice = Some(message);
                RtcReduceOutcome::changed()
            }
            RtcInternalEvent::MicUnavailableChanged { warning } => {
                if self.mic_unavailable_warning == warning {
                    RtcReduceOutcome::noop()
                } else {
                    self.mic_unavailable_warning = warning;
                    RtcReduceOutcome::changed()
                }
            }
            RtcInternalEvent::Error {
                scope,
                message,
                fatal,
            } => {
                self.last_error = Some(message.clone());
                if fatal {
                    self.reset_to_idle();
                    self.connection = CallConnectionState::Failed(message.clone());
                    self.last_error = Some(message.clone());
                }
                RtcReduceOutcome {
                    state_changed: true,
                    effects: Vec::new(),
                    edge_events: vec![(scope, message)],
                }
            }
        }
    }

    fn reduce_join_call(&mut self, room_id: String, force_takeover: bool) -> RtcReduceOutcome {
        let trimmed = room_id.trim();
        if trimmed.is_empty() {
            return self.fail_validation("join_call", "room_id must not be empty");
        }
        if self.call_join_blocked_rooms.contains(trimmed) {
            self.call_notice = Some(CALL_JOIN_BLOCKED_INSUFFICIENT_PL_NOTICE.to_owned());
            return self.fail_validation("join_call", CALL_JOIN_BLOCKED_INSUFFICIENT_PL_NOTICE);
        }
        if self.connection.is_active() {
            if self.active_room_id.as_deref() == Some(trimmed) {
                return RtcReduceOutcome::noop();
            }
            return self.fail_validation(
                "join_call",
                format!(
                    "already active in call `{}`",
                    self.active_room_id.as_deref().unwrap_or("")
                ),
            );
        }

        let force_muted = self.call_muted_rooms.contains(trimmed);
        self.connection = CallConnectionState::DiscoveringFocus;
        self.active_room_id = Some(trimmed.to_owned());
        self.active_focus = None;
        self.local_participant_id = None;
        self.mic_force_muted_by_room = force_muted;
        if force_muted {
            self.ptt_pressed = false;
            self.call_notice = Some(CALL_MUTED_BY_MODERATOR_NOTICE.to_owned());
        } else {
            self.call_notice = None;
        }
        self.participants.clear();
        self.active_screenshare = None;
        self.local_screenshare_audio_active = false;
        self.local_testing_mic = false;
        self.pending_takeover_prompt = None;
        self.mic_unavailable_warning = None;
        self.last_error = None;
        self.telemetry = CallTelemetry::default();

        RtcReduceOutcome::with_effect(
            true,
            RtcEffect::JoinRoomCall {
                room_id: trimmed.to_owned(),
                voice_profile: self.voice_profile,
                voice_input_mode: self.voice_input_mode,
                force_takeover,
            },
        )
    }

    fn update_participant_stream_volume(
        &mut self,
        participant_id: &str,
        stream: AudioTrackRole,
        gain: f32,
    ) -> RtcReduceOutcome {
        let clean_gain = sanitize_participant_gain(gain);
        self.mutate_participant_override(participant_id, |ov| {
            ov.set_gain(stream, clean_gain);
        })
    }

    fn update_participant_stream_muted(
        &mut self,
        participant_id: &str,
        stream: AudioTrackRole,
        muted: bool,
    ) -> RtcReduceOutcome {
        self.mutate_participant_override(participant_id, |ov| {
            ov.set_muted(stream, muted);
        })
    }

    fn mutate_participant_override<F>(
        &mut self,
        participant_id: &str,
        mutate: F,
    ) -> RtcReduceOutcome
    where
        F: FnOnce(&mut ParticipantVolumeOverride),
    {
        let key = self.resolve_volume_key(participant_id);
        if key.is_empty() {
            return RtcReduceOutcome::noop();
        }
        let mut ov = self
            .participant_volume_overrides
            .get(&key)
            .copied()
            .unwrap_or_default()
            .sanitized();
        let prev = ov;
        mutate(&mut ov);
        ov = ov.sanitized();

        let override_changed = if ov.is_default() {
            self.participant_volume_overrides.remove(&key).is_some()
        } else {
            if !self.participant_volume_overrides.contains_key(&key)
                && self.participant_volume_overrides.len() >= MAX_PARTICIPANT_VOLUME_OVERRIDES
            {
                if let Some(first_key) = self.participant_volume_overrides.keys().next().cloned() {
                    self.participant_volume_overrides.remove(&first_key);
                }
            }
            let prev_stored = self.participant_volume_overrides.insert(key.clone(), ov);
            prev_stored != Some(ov)
        };

        let mut participant_changed = false;
        for (pid, p) in &mut self.participants {
            let p_key = if !p.user_id.trim().is_empty() {
                canonical_participant_volume_key(&p.user_id)
            } else {
                canonical_participant_volume_key(pid)
            };
            if p_key == key || pid == participant_id {
                let before = (
                    p.voice_gain,
                    p.voice_locally_muted,
                    p.screenshare_audio_gain,
                    p.screenshare_audio_locally_muted,
                );
                p.apply_volume_override(ov);
                let after = (
                    p.voice_gain,
                    p.voice_locally_muted,
                    p.screenshare_audio_gain,
                    p.screenshare_audio_locally_muted,
                );
                if before != after {
                    participant_changed = true;
                }
            }
        }

        if !override_changed && !participant_changed && prev == ov {
            return RtcReduceOutcome::noop();
        }

        RtcReduceOutcome::with_effect(true, RtcEffect::SyncPlaybackMixerState)
    }

    fn reset_participant_volumes(&mut self, participant_id: &str) -> RtcReduceOutcome {
        let key = self.resolve_volume_key(participant_id);
        if key.is_empty() {
            return RtcReduceOutcome::noop();
        }
        let mut changed = self.participant_volume_overrides.remove(&key).is_some();
        if key != participant_id {
            changed |= self
                .participant_volume_overrides
                .remove(participant_id)
                .is_some();
        }
        let def = ParticipantVolumeOverride::default();
        for (pid, p) in &mut self.participants {
            let p_key = if !p.user_id.trim().is_empty() {
                canonical_participant_volume_key(&p.user_id)
            } else {
                canonical_participant_volume_key(pid)
            };
            if p_key == key || pid == participant_id {
                let before = (
                    p.voice_gain,
                    p.voice_locally_muted,
                    p.screenshare_audio_gain,
                    p.screenshare_audio_locally_muted,
                );
                p.apply_volume_override(def);
                let after = (
                    p.voice_gain,
                    p.voice_locally_muted,
                    p.screenshare_audio_gain,
                    p.screenshare_audio_locally_muted,
                );
                if before != after {
                    changed = true;
                }
            }
        }
        if changed {
            RtcReduceOutcome::with_effect(true, RtcEffect::SyncPlaybackMixerState)
        } else {
            RtcReduceOutcome::noop()
        }
    }

    fn hydrate_participant_volumes(
        &mut self,
        overrides: std::collections::HashMap<String, ParticipantVolumeOverride>,
    ) -> RtcReduceOutcome {
        let mut next: BTreeMap<String, ParticipantVolumeOverride> = BTreeMap::new();
        for (raw_key, ov) in overrides {
            let key = canonical_participant_volume_key(&raw_key);
            if key.is_empty() {
                continue;
            }
            let clean = ov.sanitized();
            if clean.is_default() {
                continue;
            }
            next.insert(key, clean);
        }
        while next.len() > MAX_PARTICIPANT_VOLUME_OVERRIDES {
            if let Some(first) = next.keys().next().cloned() {
                next.remove(&first);
            } else {
                break;
            }
        }

        let overrides_changed = self.participant_volume_overrides != next;
        self.participant_volume_overrides = next;

        let mut participant_changed = false;
        for (pid, p) in &mut self.participants {
            let p_key = if !p.user_id.trim().is_empty() {
                canonical_participant_volume_key(&p.user_id)
            } else {
                canonical_participant_volume_key(pid)
            };
            let ov = self
                .participant_volume_overrides
                .get(&p_key)
                .or_else(|| self.participant_volume_overrides.get(pid))
                .copied()
                .unwrap_or_default()
                .sanitized();
            let before = (
                p.voice_gain,
                p.voice_locally_muted,
                p.screenshare_audio_gain,
                p.screenshare_audio_locally_muted,
            );
            p.apply_volume_override(ov);
            let after = (
                p.voice_gain,
                p.voice_locally_muted,
                p.screenshare_audio_gain,
                p.screenshare_audio_locally_muted,
            );
            if before != after {
                participant_changed = true;
            }
        }

        if overrides_changed || participant_changed {
            RtcReduceOutcome::with_effect(true, RtcEffect::SyncPlaybackMixerState)
        } else {
            RtcReduceOutcome::noop()
        }
    }

    fn fail_validation(&mut self, scope: &str, message: impl Into<String>) -> RtcReduceOutcome {
        let msg = message.into();
        self.last_error = Some(msg.clone());
        RtcReduceOutcome {
            state_changed: true,
            effects: Vec::new(),
            edge_events: vec![(scope.to_owned(), msg)],
        }
    }

    fn clear_video_telemetry(&mut self) {
        self.telemetry.video_codec = None;
        self.telemetry.resolution = None;
        self.telemetry.fps = 0.0;
        self.telemetry.video_bitrate_kbps = 0;
        self.telemetry.encoder_backend = None;
        self.telemetry.encoder_implementation = None;
    }

    fn reduce_room_moderation(
        &mut self,
        event: crate::protocol::RtcRoomModerationEvent,
    ) -> RtcReduceOutcome {
        use crate::protocol::RtcRoomModerationEvent;

        match event {
            RtcRoomModerationEvent::MembershipRevoked {
                room_id,
                banned,
                reason,
            } => {
                let trimmed = room_id.trim();
                if trimmed.is_empty() {
                    return RtcReduceOutcome::noop();
                }
                let blocked_changed = self.call_join_blocked_rooms.remove(trimmed);
                let muted_changed = self.call_muted_rooms.remove(trimmed);
                let in_target_call =
                    self.connection.is_active() && self.active_room_id.as_deref() == Some(trimmed);
                if !in_target_call {
                    return if blocked_changed || muted_changed {
                        RtcReduceOutcome::changed()
                    } else {
                        RtcReduceOutcome::noop()
                    };
                }
                let base = if banned {
                    "Disconnected from call: you were banned from this room."
                } else {
                    "Disconnected from call: you were removed from this room."
                };
                let notice = match reason.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                    Some(r) => format!("{base} ({r})"),
                    None => base.to_owned(),
                };
                self.reset_to_idle();
                self.call_notice = Some(notice.clone());
                RtcReduceOutcome::with_effect(
                    true,
                    RtcEffect::ForceDisconnectCall {
                        room_id: trimmed.to_owned(),
                        notice,
                    },
                )
            }
            RtcRoomModerationEvent::CallMembershipRedacted {
                room_id,
                moderator_id,
                reason,
            } => {
                let trimmed = room_id.trim();
                if trimmed.is_empty() {
                    return RtcReduceOutcome::noop();
                }
                let in_target_call =
                    self.connection.is_active() && self.active_room_id.as_deref() == Some(trimmed);
                if !in_target_call {
                    return RtcReduceOutcome::noop();
                }
                let moderator = moderator_id.trim();
                let base = if moderator.is_empty() {
                    "Disconnected from call by a moderator".to_owned()
                } else {
                    format!("Disconnected from call by {moderator}")
                };
                let notice =
                    match reason.as_deref().map(str::trim).filter(|s| {
                        !s.is_empty() && !s.eq_ignore_ascii_case("Disconnected from call")
                    }) {
                        Some(r) => format!("{base} ({r})"),
                        None => base,
                    };
                self.reset_to_idle();
                self.call_notice = Some(notice.clone());
                RtcReduceOutcome::with_effect(
                    true,
                    RtcEffect::ForceDisconnectCall {
                        room_id: trimmed.to_owned(),
                        notice,
                    },
                )
            }
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id,
                local_power_level,
                events_default,
                call_member_level,
            } => {
                let trimmed = room_id.trim();
                if trimmed.is_empty() {
                    return RtcReduceOutcome::noop();
                }
                let is_creator = local_power_level == PRIVILEGED_CREATOR_POWER_LEVEL;
                let can_be_in_call = is_creator || local_power_level >= call_member_level;
                let can_speak = is_creator || local_power_level >= events_default;

                let mut state_changed = if !can_be_in_call {
                    self.call_join_blocked_rooms.insert(trimmed.to_owned())
                } else {
                    self.call_join_blocked_rooms.remove(trimmed)
                };
                let muted_room_changed = if !can_speak {
                    self.call_muted_rooms.insert(trimmed.to_owned())
                } else {
                    self.call_muted_rooms.remove(trimmed)
                };
                state_changed |= muted_room_changed;

                let in_target_call =
                    self.connection.is_active() && self.active_room_id.as_deref() == Some(trimmed);
                if !in_target_call {
                    if can_be_in_call
                        && self.call_notice.as_deref()
                            == Some(CALL_JOIN_BLOCKED_INSUFFICIENT_PL_NOTICE)
                    {
                        self.call_notice = None;
                        state_changed = true;
                    }
                    return if state_changed {
                        RtcReduceOutcome::changed()
                    } else {
                        RtcReduceOutcome::noop()
                    };
                }

                if !can_be_in_call {
                    let notice = CALL_DISCONNECTED_INSUFFICIENT_PL_NOTICE.to_owned();
                    self.reset_to_idle();
                    self.call_notice = Some(notice.clone());
                    return RtcReduceOutcome::with_effect(
                        true,
                        RtcEffect::ForceDisconnectCall {
                            room_id: trimmed.to_owned(),
                            notice,
                        },
                    );
                }

                if !can_speak {
                    let newly_locked = !self.mic_force_muted_by_room;
                    let ptt_changed = self.ptt_pressed;
                    self.mic_force_muted_by_room = true;
                    // Never overwrite local `mic_muted` or `mic_muted_before_deafen` on server-mute.
                    self.ptt_pressed = false;
                    if newly_locked {
                        self.call_notice = Some(CALL_MUTED_BY_MODERATOR_NOTICE.to_owned());
                    }
                    let mut effects = Vec::new();
                    if newly_locked {
                        effects.push(RtcEffect::ApplyLocalMuteDeafen {
                            mic_muted: self.mic_muted,
                            deafened: self.deafened,
                            server_muted: true,
                        });
                    }
                    if ptt_changed {
                        effects.push(RtcEffect::SetPttGate { pressed: false });
                    }
                    if state_changed || newly_locked || ptt_changed {
                        return RtcReduceOutcome {
                            state_changed: true,
                            effects,
                            edge_events: Vec::new(),
                        };
                    }
                    return RtcReduceOutcome::noop();
                }

                // PL recovered (`can_be_in_call && can_speak`): clear server-mute while keeping
                // local `mic_muted` and `mic_muted_before_deafen` untouched, and immediately
                // re-sync outbound mic gating + LiveKit track mute state.
                if self.mic_force_muted_by_room {
                    self.mic_force_muted_by_room = false;
                    if self.call_notice.as_deref() == Some(CALL_MUTED_BY_MODERATOR_NOTICE) {
                        self.call_notice = None;
                    }
                    return RtcReduceOutcome::with_effect(
                        true,
                        RtcEffect::ApplyLocalMuteDeafen {
                            mic_muted: self.mic_muted,
                            deafened: self.deafened,
                            server_muted: false,
                        },
                    );
                }
                if state_changed {
                    RtcReduceOutcome::changed()
                } else {
                    RtcReduceOutcome::noop()
                }
            }
        }
    }

    fn reset_to_idle(&mut self) {
        self.connection = CallConnectionState::Idle;
        self.active_room_id = None;
        self.active_focus = None;
        self.local_participant_id = None;
        self.mic_force_muted_by_room = false;
        self.ptt_pressed = false;
        self.active_screenshare = None;
        self.local_screenshare_audio_active = false;
        self.local_testing_mic = false;
        self.mic_unavailable_warning = None;
        self.participants.clear();
        self.remote_departed_at_ms.clear();
        self.telemetry = CallTelemetry::default();
    }
}

#[cfg(test)]
mod tests {
    use ratrix_media::{software_fallback_encoder, EncoderBackend, VideoCodec};

    use super::*;
    use crate::{
        encoder::{FrameRatePreset, ResolutionPreset, ScreenshareConfig},
        protocol::RtcCommand,
        telemetry::CallE2eeStatus,
    };

    fn test_state() -> RtcState {
        RtcState::new(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        })
    }

    fn connected_state(hardware: HardwareCapabilities) -> RtcState {
        let mut state = RtcState::new(hardware);
        state.reduce_command(RtcCommand::JoinCall {
            room_id: "!voice:localhost".to_owned(),
        });
        state.reduce_internal_event(RtcInternalEvent::FocusDiscovered {
            room_id: "!voice:localhost".to_owned(),
            focus: LivekitFocusSpec {
                alias: "!voice:localhost".to_owned(),
                service_url: "http://localhost:8080".to_owned(),
            },
        });
        state.reduce_internal_event(RtcInternalEvent::TransportConnected {
            room_id: "!voice:localhost".to_owned(),
            local_participant_id: "@alice:localhost:ADEV".to_owned(),
            e2ee_status: CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 0,
            },
        });
        assert_eq!(state.connection, CallConnectionState::Connected);
        state
    }

    // P01 T1-1: the host reconciles runtime encoders lazily and pushes the result to the actor;
    // later screenshare validation must use the pushed (reconciled) capabilities.
    #[test]
    fn update_hardware_capabilities_command_drives_later_screenshare_validation() {
        let nvenc = ratrix_media::EncoderCapability {
            backend: EncoderBackend::Nvenc,
            display_name: "NVIDIA NVENC".to_owned(),
            gpu_id: Some("dgpu".to_owned()),
            gpu_class: None,
            supported_codecs: vec![VideoCodec::H264],
            vram_fps_tradeoff: String::new(),
            is_hardware: true,
            available: true,
        };
        let raw = HardwareCapabilities {
            encoders: vec![nvenc, software_fallback_encoder()],
            ..Default::default()
        };
        let reconciled = crate::encoder::reconcile_hardware_with_runtime_encoders(
            raw.clone(),
            &[EncoderBackend::Software],
        );
        let cfg = ScreenshareConfig {
            codec: VideoCodec::H264,
            preferred_backend: Some(EncoderBackend::Nvenc),
            ..Default::default()
        };

        let mut before = connected_state(raw);
        before.reduce_command(RtcCommand::StartScreenshare(cfg.clone()));
        assert_eq!(
            before
                .active_screenshare
                .as_ref()
                .unwrap()
                .selected_encoder
                .backend,
            EncoderBackend::Nvenc
        );

        let mut after = connected_state(HardwareCapabilities::default());
        let update =
            after.reduce_command(RtcCommand::UpdateHardwareCapabilities(reconciled.clone()));
        assert!(!update.state_changed);
        assert!(update.effects.is_empty() && update.edge_events.is_empty());
        assert_eq!(after.hardware, reconciled);
        after.reduce_command(RtcCommand::StartScreenshare(cfg));
        assert_eq!(
            after
                .active_screenshare
                .as_ref()
                .unwrap()
                .selected_encoder
                .backend,
            EncoderBackend::Software
        );
    }

    #[test]
    fn join_screenshare_participant_audio_and_leave_transitions() {
        let mut state = test_state();

        // Cannot start screenshare before call is Connected.
        let early =
            state.reduce_command(RtcCommand::StartScreenshare(ScreenshareConfig::default()));
        assert!(!early.edge_events.is_empty());
        assert!(state.active_screenshare.is_none());

        // Join transitions to DiscoveringFocus.
        let join = state.reduce_command(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });
        assert_eq!(state.connection, CallConnectionState::DiscoveringFocus);
        assert_eq!(join.effects.len(), 1);

        state.reduce_internal_event(RtcInternalEvent::FocusDiscovered {
            room_id: "!voice:localhost:8008".to_owned(),
            focus: LivekitFocusSpec {
                alias: "!voice:localhost:8008".to_owned(),
                service_url: "http://localhost:8080".to_owned(),
            },
        });
        assert_eq!(state.connection, CallConnectionState::Joining);

        state.reduce_internal_event(RtcInternalEvent::TransportConnected {
            room_id: "!voice:localhost:8008".to_owned(),
            local_participant_id: "@alice:localhost:8008:ADEV".to_owned(),
            e2ee_status: CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 0,
            },
        });
        assert_eq!(state.connection, CallConnectionState::Connected);

        // Start screenshare validates against HardwareCapabilities.
        let share = state.reduce_command(RtcCommand::StartScreenshare(ScreenshareConfig {
            codec: VideoCodec::Vp9,
            resolution: ResolutionPreset::P1080,
            fps: FrameRatePreset::Fps60,
            max_bitrate_bps: 6_000_000,
            simulcast: true,
            preferred_backend: Some(EncoderBackend::Software),
            include_system_audio: true,
            ..Default::default()
        }));
        assert!(share.edge_events.is_empty());
        assert_eq!(
            state
                .active_screenshare
                .as_ref()
                .unwrap()
                .selected_encoder
                .backend,
            EncoderBackend::Software
        );

        // Remote participant joins -> independent Voice vs Stream audio adjustments.
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            user_id: "@bob:localhost:8008".to_owned(),
            device_id: "BDEV".to_owned(),
            display_name: Some("Bob".to_owned()),
        });
        let v = state.reduce_command(RtcCommand::SetParticipantVoiceVolume {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            volume: 1.5,
        });
        assert_eq!(v.effects, vec![RtcEffect::SyncPlaybackMixerState]);
        let s = state.reduce_command(RtcCommand::SetParticipantStreamMuted {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            stream: AudioTrackRole::ScreenShareAudio,
            muted: true,
        });
        assert_eq!(s.effects, vec![RtcEffect::SyncPlaybackMixerState]);

        let bob = &state.participants["@bob:localhost:8008:BDEV"];
        assert_eq!(bob.audio.voice_volume, 1.5);
        assert_eq!(bob.voice_gain, 1.5);
        assert!(!bob.audio.voice_muted);
        assert!(!bob.voice_locally_muted);
        assert!(bob.audio.stream_muted);
        assert!(bob.screenshare_audio_locally_muted);

        // Leave resets cleanly.
        let leave = state.reduce_command(RtcCommand::LeaveCall);
        assert_eq!(state.connection, CallConnectionState::Idle);
        assert!(state.participants.is_empty());
        assert!(state.active_screenshare.is_none());
        assert_eq!(leave.effects, vec![RtcEffect::LeaveRoomCall]);
    }

    #[test]
    fn deafen_saves_unmuted_mic_and_undeafen_restores_unmuted() {
        let mut state = test_state();
        assert!(!state.mic_muted);
        assert!(!state.deafened);

        let d1 = state.reduce_command(RtcCommand::SetDeafened(true));
        assert!(d1.state_changed);
        assert!(state.deafened);
        assert!(state.mic_muted);
        assert_eq!(state.mic_muted_before_deafen, Some(false));
        assert_eq!(
            d1.effects,
            vec![
                RtcEffect::ApplyLocalMuteDeafen {
                    mic_muted: true,
                    deafened: true,
                    server_muted: false,
                },
                RtcEffect::SyncPlaybackMixerState,
            ]
        );

        let d0 = state.reduce_command(RtcCommand::SetDeafened(false));
        assert!(d0.state_changed);
        assert!(!state.deafened);
        assert!(!state.mic_muted);
        assert_eq!(state.mic_muted_before_deafen, None);
        assert_eq!(
            d0.effects,
            vec![
                RtcEffect::ApplyLocalMuteDeafen {
                    mic_muted: false,
                    deafened: false,
                    server_muted: false,
                },
                RtcEffect::SyncPlaybackMixerState,
            ]
        );
    }

    #[test]
    fn deafen_saves_muted_mic_and_undeafen_keeps_mic_muted() {
        let mut state = test_state();
        state.reduce_command(RtcCommand::SetMicMuted(true));
        assert!(state.mic_muted);

        let d1 = state.reduce_command(RtcCommand::SetDeafened(true));
        assert!(d1.state_changed);
        assert!(state.deafened);
        assert!(state.mic_muted);
        assert_eq!(state.mic_muted_before_deafen, Some(true));

        let d0 = state.reduce_command(RtcCommand::SetDeafened(false));
        assert!(d0.state_changed);
        assert!(!state.deafened);
        assert!(state.mic_muted);
        assert_eq!(state.mic_muted_before_deafen, None);
        assert_eq!(
            d0.effects,
            vec![
                RtcEffect::ApplyLocalMuteDeafen {
                    mic_muted: true,
                    deafened: false,
                    server_muted: false,
                },
                RtcEffect::SyncPlaybackMixerState,
            ]
        );
    }

    #[test]
    fn manual_mic_unmute_while_deafened_disables_deafen() {
        for initially_muted in [false, true] {
            let mut state = test_state();
            if initially_muted {
                state.reduce_command(RtcCommand::SetMicMuted(true));
            }
            state.reduce_command(RtcCommand::SetDeafened(true));
            assert!(state.deafened);
            assert!(state.mic_muted);

            let unmute = state.reduce_command(RtcCommand::SetMicMuted(false));
            assert!(unmute.state_changed);
            assert!(!state.deafened);
            assert!(!state.mic_muted);
            assert_eq!(state.mic_muted_before_deafen, None);
            assert_eq!(
                unmute.effects,
                vec![
                    RtcEffect::ApplyLocalMuteDeafen {
                        mic_muted: false,
                        deafened: false,
                        server_muted: false,
                    },
                    RtcEffect::SyncPlaybackMixerState,
                ]
            );
        }
    }

    #[test]
    fn idempotent_deafen_does_not_clobber_saved_mic_state() {
        let mut state = test_state();
        state.reduce_command(RtcCommand::SetDeafened(true));
        assert_eq!(state.mic_muted_before_deafen, Some(false));

        let second = state.reduce_command(RtcCommand::SetDeafened(true));
        assert!(!second.state_changed);
        assert!(second.effects.is_empty());
        assert_eq!(state.mic_muted_before_deafen, Some(false));
    }

    #[test]
    fn stop_screenshare_is_idempotent_while_connected_and_clears_video_telemetry() {
        let mut state = test_state();
        state.reduce_command(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });
        state.reduce_internal_event(RtcInternalEvent::TransportConnected {
            room_id: "!voice:localhost:8008".to_owned(),
            local_participant_id: "@alice:localhost:8008:ADEV".to_owned(),
            e2ee_status: CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 0,
            },
        });
        state.reduce_command(RtcCommand::StartScreenshare(ScreenshareConfig::default()));
        state.telemetry.video_codec = Some(VideoCodec::H264);
        state.telemetry.resolution = Some((1920, 1080));
        state.telemetry.fps = 60.0;
        state.telemetry.video_bitrate_kbps = 4_500;
        state.telemetry.encoder_backend = Some(EncoderBackend::Software);

        let first = state.reduce_command(RtcCommand::StopScreenshare);
        assert!(first.state_changed);
        assert_eq!(first.effects, vec![RtcEffect::StopScreenshare]);
        assert!(state.active_screenshare.is_none());
        assert_eq!(state.telemetry.video_codec, None);
        assert_eq!(state.telemetry.resolution, None);
        assert_eq!(state.telemetry.video_bitrate_kbps, 0);

        let second = state.reduce_command(RtcCommand::StopScreenshare);
        assert!(!second.state_changed);
        assert_eq!(second.effects, vec![RtcEffect::StopScreenshare]);
    }

    #[test]
    fn screenshare_failed_clears_active_screenshare_and_video_telemetry() {
        let mut state = test_state();
        state.reduce_command(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });
        state.reduce_internal_event(RtcInternalEvent::TransportConnected {
            room_id: "!voice:localhost:8008".to_owned(),
            local_participant_id: "@alice:localhost:8008:ADEV".to_owned(),
            e2ee_status: CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 0,
            },
        });
        state.reduce_command(RtcCommand::StartScreenshare(ScreenshareConfig::default()));
        state.telemetry.video_codec = Some(VideoCodec::Vp8);
        assert!(state.active_screenshare.is_some());

        let fail = state.reduce_internal_event(RtcInternalEvent::ScreenshareFailed {
            message: "portal cancelled".to_owned(),
        });
        assert!(fail.state_changed);
        assert!(state.active_screenshare.is_none());
        assert_eq!(state.telemetry.video_codec, None);
        assert_eq!(state.last_error.as_deref(), Some("portal cancelled"));
        assert_eq!(
            fail.edge_events,
            vec![("screenshare".to_owned(), "portal cancelled".to_owned())]
        );
    }

    #[test]
    fn screenshare_audio_toggle_and_remote_badge_state_transitions() {
        let mut state = test_state();

        // Toggling screenshare audio while not sharing fails validation cleanly.
        let early = state.reduce_command(RtcCommand::SetScreenshareAudioEnabled { enabled: true });
        assert!(early.state_changed);
        assert!(early.effects.is_empty());
        assert_eq!(early.edge_events.len(), 1);
        assert_eq!(early.edge_events[0].0, "screenshare_audio");

        state.reduce_command(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });
        state.reduce_internal_event(RtcInternalEvent::TransportConnected {
            room_id: "!voice:localhost:8008".to_owned(),
            local_participant_id: "@alice:localhost:8008:ADEV".to_owned(),
            e2ee_status: CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 0,
            },
        });
        state.reduce_command(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        }));
        assert!(!state.local_screenshare_audio_active);

        // Enabling mid-share emits effect without optimistically flipping state until confirmed.
        let enable_cmd =
            state.reduce_command(RtcCommand::SetScreenshareAudioEnabled { enabled: true });
        assert!(!enable_cmd.state_changed);
        assert_eq!(
            enable_cmd.effects,
            vec![RtcEffect::SetScreenshareAudioEnabled { enabled: true }]
        );

        let confirmed = state
            .reduce_internal_event(RtcInternalEvent::LocalScreenshareAudioState { active: true });
        assert!(confirmed.state_changed);
        assert!(state.local_screenshare_audio_active);
        assert!(
            state
                .active_screenshare
                .as_ref()
                .unwrap()
                .config
                .include_system_audio
        );

        // Disabling mid-share updates state immediately and emits teardown effect.
        let disable_cmd =
            state.reduce_command(RtcCommand::SetScreenshareAudioEnabled { enabled: false });
        assert!(disable_cmd.state_changed);
        assert!(!state.local_screenshare_audio_active);
        assert_eq!(
            disable_cmd.effects,
            vec![RtcEffect::SetScreenshareAudioEnabled { enabled: false }]
        );

        // Re-enable and then StopScreenshare resets local_screenshare_audio_active while staying Connected.
        state.reduce_internal_event(RtcInternalEvent::LocalScreenshareAudioState { active: true });
        assert!(state.local_screenshare_audio_active);
        state.reduce_command(RtcCommand::StopScreenshare);
        assert!(!state.local_screenshare_audio_active);
        assert!(state.active_screenshare.is_none());
        assert_eq!(state.connection, CallConnectionState::Connected);

        // Remote screenshare audio badge tracking.
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            user_id: "@bob:localhost:8008".to_owned(),
            device_id: "BDEV".to_owned(),
            display_name: Some("Bob".to_owned()),
        });
        assert!(!state.participants["@bob:localhost:8008:BDEV"].has_screenshare_audio);
        state.reduce_internal_event(RtcInternalEvent::RemoteScreenshareAudioState {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            active: true,
        });
        assert!(state.participants["@bob:localhost:8008:BDEV"].has_screenshare_audio);
        state.reduce_internal_event(RtcInternalEvent::RemoteScreenshareAudioState {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            active: false,
        });
        assert!(!state.participants["@bob:localhost:8008:BDEV"].has_screenshare_audio);
    }

    #[test]
    fn volume_overrides_sanitize_isolate_hydrate_and_survive_rejoin() {
        let mut state = test_state();

        // Hydrate saved overrides before joining a call.
        let mut saved = std::collections::HashMap::new();
        saved.insert(
            "@bob:localhost:8008:OLDDEV".to_owned(),
            ParticipantVolumeOverride {
                voice_gain: 3.5, // clamped to 2.0
                voice_muted: false,
                screenshare_gain: -0.5, // clamped to 0.0
                screenshare_muted: false,
            },
        );
        saved.insert(
            "@default:localhost:8008".to_owned(),
            ParticipantVolumeOverride::default(), // pruned
        );
        let hydrated =
            state.reduce_command(RtcCommand::HydrateParticipantVolumes { overrides: saved });
        assert!(hydrated.state_changed);
        assert_eq!(hydrated.effects, vec![RtcEffect::SyncPlaybackMixerState]);
        assert_eq!(state.participant_volume_overrides.len(), 1);
        assert_eq!(
            state.participant_volume_overrides["@bob:localhost:8008"],
            ParticipantVolumeOverride {
                voice_gain: 2.0,
                voice_muted: false,
                screenshare_gain: 0.0,
                screenshare_muted: false,
            }
        );

        // Join call and connect Bob on a brand-new device ID -> hydrated override applies automatically.
        state.reduce_command(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:localhost:8008:NEWDEV".to_owned(),
            user_id: "@bob:localhost:8008".to_owned(),
            device_id: "NEWDEV".to_owned(),
            display_name: Some("Bob".to_owned()),
        });
        let bob = &state.participants["@bob:localhost:8008:NEWDEV"];
        assert_eq!(bob.voice_gain, 2.0);
        assert_eq!(bob.screenshare_audio_gain, 0.0);

        // Adjust streams independently & sanitize NaN -> 1.0.
        state.reduce_command(RtcCommand::SetParticipantStreamVolume {
            participant_id: "@bob:localhost:8008:NEWDEV".to_owned(),
            stream: AudioTrackRole::Voice,
            gain: f32::NAN,
        });
        state.reduce_command(RtcCommand::SetParticipantStreamVolume {
            participant_id: "@bob:localhost:8008:NEWDEV".to_owned(),
            stream: AudioTrackRole::ScreenShareAudio,
            gain: 0.45,
        });
        state.reduce_command(RtcCommand::SetParticipantStreamMuted {
            participant_id: "@bob:localhost:8008:NEWDEV".to_owned(),
            stream: AudioTrackRole::Voice,
            muted: true,
        });
        let bob = &state.participants["@bob:localhost:8008:NEWDEV"];
        assert_eq!(bob.voice_gain, 1.0);
        assert!(bob.voice_locally_muted);
        assert_eq!(bob.screenshare_audio_gain, 0.45);
        assert!(!bob.screenshare_audio_locally_muted);

        // LeaveCall preserves participant_volume_overrides across sessions.
        state.reduce_command(RtcCommand::LeaveCall);
        assert!(state.participants.is_empty());
        assert!(state
            .participant_volume_overrides
            .contains_key("@bob:localhost:8008"));

        // ResetParticipantVolumes prunes the override.
        let reset = state.reduce_command(RtcCommand::ResetParticipantVolumes {
            participant_id: "@bob:localhost:8008:NEWDEV".to_owned(),
        });
        assert!(reset.state_changed);
        assert!(!state
            .participant_volume_overrides
            .contains_key("@bob:localhost:8008"));
    }

    #[test]
    fn mic_testing_state_propagates_and_clears_on_stop_and_leave() {
        let mut state = RtcState::new(HardwareCapabilities::default());
        assert!(!state.local_testing_mic);

        // Idle call ignores active=true for in-call state while still emitting safe reset effect.
        let idle = state.reduce_command(RtcCommand::SetMicTestingState {
            active: true,
            loopback: true,
        });
        assert!(!state.local_testing_mic);
        assert_eq!(
            idle.effects,
            vec![RtcEffect::ApplyMicTestingState {
                active: false,
                loopback: false,
            }]
        );

        // Connect and connect a remote peer.
        state.connection = CallConnectionState::Connected;
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:hs:BDEV".to_owned(),
            user_id: "@bob:hs".to_owned(),
            device_id: "BDEV".to_owned(),
            display_name: Some("Bob".to_owned()),
        });

        let on = state.reduce_command(RtcCommand::SetMicTestingState {
            active: true,
            loopback: true,
        });
        assert!(on.state_changed);
        assert!(state.local_testing_mic);
        assert_eq!(
            on.effects,
            vec![RtcEffect::ApplyMicTestingState {
                active: true,
                loopback: true,
            }]
        );

        // Remote testing_mic update toggles badge on Bob.
        let rem_on = state.reduce_internal_event(RtcInternalEvent::RemoteMicTestState {
            participant_id: "@bob:hs:BDEV".to_owned(),
            testing_mic: true,
        });
        assert!(rem_on.state_changed);
        assert!(state.participants["@bob:hs:BDEV"].testing_mic);

        // Stop clears local_testing_mic and loopback.
        let off = state.reduce_command(RtcCommand::SetMicTestingState {
            active: false,
            loopback: false,
        });
        assert!(off.state_changed);
        assert!(!state.local_testing_mic);
        assert_eq!(
            off.effects,
            vec![RtcEffect::ApplyMicTestingState {
                active: false,
                loopback: false,
            }]
        );

        // Leaving call resets local_testing_mic even if still active.
        state.reduce_command(RtcCommand::SetMicTestingState {
            active: true,
            loopback: true,
        });
        assert!(state.local_testing_mic);
        state.reduce_command(RtcCommand::LeaveCall);
        assert!(!state.local_testing_mic);
        assert!(state.participants.is_empty());
    }

    #[test]
    fn update_screenshare_reducer_routes_res_fps_live_and_restarts_other_changes() {
        let mut state = connected_state(HardwareCapabilities {
            encoders: vec![ratrix_media::software_fallback_encoder()],
            ..Default::default()
        });
        let base_cfg = ScreenshareConfig {
            codec: VideoCodec::H264,
            resolution: ResolutionPreset::P1080,
            fps: FrameRatePreset::Fps30,
            max_bitrate_bps: 4_500_000,
            include_system_audio: true,
            capture_source_id: Some("display-0".to_owned()),
            ..Default::default()
        };
        let started = state.reduce_command(RtcCommand::StartScreenshare(base_cfg.clone()));
        assert!(matches!(
            started.effects.as_slice(),
            [RtcEffect::StartOrUpdateScreenshare { restart: false, .. }]
        ));
        state.reduce_internal_event(RtcInternalEvent::LocalScreenshareAudioState { active: true });
        assert!(state.local_screenshare_audio_active);

        // Changing resolution + FPS only takes the live in-place update path and preserves audio.
        let live_cfg = ScreenshareConfig {
            resolution: ResolutionPreset::P720,
            fps: FrameRatePreset::Fps60,
            ..base_cfg.clone()
        };
        let live_out = state.reduce_command(RtcCommand::UpdateScreenshare(live_cfg.clone()));
        assert!(live_out.state_changed);
        assert!(
            state.local_screenshare_audio_active,
            "live resolution/FPS update must keep screenshare audio active without restart"
        );
        assert_eq!(
            live_out.effects,
            vec![RtcEffect::UpdateScreenshareVideoParams {
                resolution: ResolutionPreset::P720,
                fps: FrameRatePreset::Fps60,
            }]
        );
        assert_eq!(
            state.active_screenshare.as_ref().unwrap().config.resolution,
            ResolutionPreset::P720
        );
        assert_eq!(
            state.active_screenshare.as_ref().unwrap().config.fps,
            FrameRatePreset::Fps60
        );

        // Changing bitrate requires restart/republish.
        let bitrate_out = state.reduce_command(RtcCommand::UpdateScreenshare(ScreenshareConfig {
            max_bitrate_bps: 6_500_000,
            ..live_cfg
        }));
        assert!(matches!(
            bitrate_out.effects.as_slice(),
            [RtcEffect::StartOrUpdateScreenshare { restart: true, .. }]
        ));
        assert!(!state.local_screenshare_audio_active);
    }

    #[test]
    fn mid_call_enforcement_leave_ban_pl_drop_force_mute_and_recovery() {
        use crate::protocol::RtcRoomModerationEvent;

        let connect_to = |state: &mut RtcState, room_id: &str| {
            let _ = state.reduce_command(RtcCommand::JoinCall {
                room_id: room_id.to_owned(),
            });
            state.reduce_internal_event(RtcInternalEvent::TransportConnected {
                room_id: room_id.to_owned(),
                local_participant_id: "p-local".to_owned(),
                e2ee_status: CallE2eeStatus::Unencrypted,
            });
            assert_eq!(state.connection, CallConnectionState::Connected);
        };

        // 1. Leave (kick) mid-call -> immediate disconnect + inline notice.
        let mut s = test_state();
        connect_to(&mut s, "!voice:hs");
        let leave_out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::MembershipRevoked {
                room_id: "!voice:hs".to_owned(),
                banned: false,
                reason: Some("Disconnected from call".to_owned()),
            },
        ));
        assert_eq!(s.connection, CallConnectionState::Idle);
        assert!(s.call_notice.as_deref().unwrap_or("").contains("removed"));
        assert!(matches!(
            leave_out.effects.as_slice(),
            [RtcEffect::ForceDisconnectCall { room_id, .. }] if room_id == "!voice:hs"
        ));

        // 2. Ban mid-call -> immediate disconnect + banned inline notice.
        connect_to(&mut s, "!voice:hs");
        let ban_out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::MembershipRevoked {
                room_id: "!voice:hs".to_owned(),
                banned: true,
                reason: None,
            },
        ));
        assert_eq!(s.connection, CallConnectionState::Idle);
        assert!(s.call_notice.as_deref().unwrap_or("").contains("banned"));
        assert!(matches!(
            ban_out.effects.as_slice(),
            [RtcEffect::ForceDisconnectCall { room_id, .. }] if room_id == "!voice:hs"
        ));

        // 3. PL < call.member mid-call -> immediate disconnect + rejoin gated until PL restored.
        connect_to(&mut s, "!chat:hs");
        let drop_out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!chat:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: 0,
            },
        ));
        assert_eq!(s.connection, CallConnectionState::Idle);
        assert!(s.call_join_blocked_rooms.contains("!chat:hs"));
        assert_eq!(
            s.call_notice.as_deref(),
            Some(CALL_DISCONNECTED_INSUFFICIENT_PL_NOTICE)
        );
        assert!(matches!(
            drop_out.effects.as_slice(),
            [RtcEffect::ForceDisconnectCall { room_id, .. }] if room_id == "!chat:hs"
        ));

        // Attempting to rejoin while PL < call.member is blocked.
        let blocked_join = s.reduce_command(RtcCommand::JoinCall {
            room_id: "!chat:hs".to_owned(),
        });
        assert_eq!(s.connection, CallConnectionState::Idle);
        assert!(blocked_join.effects.is_empty());

        // Restoring PL >= call.member unlocks rejoin.
        let _ = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!chat:hs".to_owned(),
                local_power_level: 0,
                events_default: 0,
                call_member_level: 0,
            },
        ));
        assert!(!s.call_join_blocked_rooms.contains("!chat:hs"));
        connect_to(&mut s, "!chat:hs");

        // 4. call.member <= PL < events_default -> stay connected, server-mute without touching local mic_muted.
        let _ = s.reduce_command(RtcCommand::SetPttPressed(true));
        let mute_out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!chat:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        assert_eq!(s.connection, CallConnectionState::Connected);
        assert!(s.mic_force_muted_by_room);
        assert!(!s.mic_muted);
        assert!(s.effective_mic_muted());
        assert!(!s.ptt_pressed);
        assert_eq!(
            s.call_notice.as_deref(),
            Some(CALL_MUTED_BY_MODERATOR_NOTICE)
        );
        assert!(mute_out.effects.contains(&RtcEffect::ApplyLocalMuteDeafen {
            mic_muted: false,
            deafened: false,
            server_muted: true,
        }));

        // Unmute and PTT attempts cannot bypass server-mute; local mic_muted stays untouched.
        let unmute_attempt = s.reduce_command(RtcCommand::SetMicMuted(false));
        assert!(!s.mic_muted);
        assert!(s.effective_mic_muted());
        assert!(unmute_attempt.effects.is_empty());
        let ptt_attempt = s.reduce_command(RtcCommand::SetPttPressed(true));
        assert!(!s.ptt_pressed);
        assert!(ptt_attempt.effects.is_empty());

        // Deafen -> undeafen preserves local mic_muted=false while keeping effective_mic_muted=true.
        let _ = s.reduce_command(RtcCommand::SetDeafened(true));
        let _ = s.reduce_command(RtcCommand::SetDeafened(false));
        assert!(!s.deafened);
        assert!(!s.mic_muted);
        assert!(s.effective_mic_muted());

        // 5. PL recovery (>= events_default) clears server-mute and immediately restores outbound audio.
        let recover_out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!chat:hs".to_owned(),
                local_power_level: 0,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        assert!(recover_out.state_changed);
        assert!(!s.mic_force_muted_by_room);
        assert!(!s.mic_muted);
        assert!(!s.effective_mic_muted());
        assert!(s.call_notice.is_none());
        assert_eq!(
            recover_out.effects,
            vec![RtcEffect::ApplyLocalMuteDeafen {
                mic_muted: false,
                deafened: false,
                server_muted: false,
            }]
        );

        // 6. Room v12+ creator (i64::MAX) is never force-muted or disconnected.
        let creator_out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!chat:hs".to_owned(),
                local_power_level: PRIVILEGED_CREATOR_POWER_LEVEL,
                events_default: 100,
                call_member_level: 100,
            },
        ));
        assert!(!creator_out.state_changed);
        assert_eq!(s.connection, CallConnectionState::Connected);
        assert!(!s.mic_force_muted_by_room);
    }

    #[test]
    fn call_membership_redacted_triggers_force_disconnect_and_preserves_rejoin() {
        use crate::protocol::RtcRoomModerationEvent;

        let mut s = test_state();
        let _ = s.reduce_command(RtcCommand::JoinCall {
            room_id: "!general:hs".to_owned(),
        });
        s.reduce_internal_event(RtcInternalEvent::TransportConnected {
            room_id: "!general:hs".to_owned(),
            local_participant_id: "p-local".to_owned(),
            e2ee_status: CallE2eeStatus::Unencrypted,
        });
        assert_eq!(s.connection, CallConnectionState::Connected);

        // Redaction for an unrelated room is ignored.
        let other = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::CallMembershipRedacted {
                room_id: "!other:hs".to_owned(),
                moderator_id: "@mod:hs".to_owned(),
                reason: Some("Disconnected from call".to_owned()),
            },
        ));
        assert!(!other.state_changed);
        assert!(other.effects.is_empty());
        assert_eq!(s.connection, CallConnectionState::Connected);

        // External redaction of local active call.member disconnects immediately with notice.
        let out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::CallMembershipRedacted {
                room_id: "!general:hs".to_owned(),
                moderator_id: "@mod:hs".to_owned(),
                reason: Some("Disconnected from call".to_owned()),
            },
        ));
        assert_eq!(s.connection, CallConnectionState::Idle);
        assert_eq!(
            s.call_notice.as_deref(),
            Some("Disconnected from call by @mod:hs")
        );
        assert!(matches!(
            out.effects.as_slice(),
            [RtcEffect::ForceDisconnectCall { room_id, notice }]
                if room_id == "!general:hs" && notice == "Disconnected from call by @mod:hs"
        ));

        // Crucially, redaction disconnect does NOT lock the user out of rejoining later.
        assert!(!s.call_join_blocked_rooms.contains("!general:hs"));
        let rejoin = s.reduce_command(RtcCommand::JoinCall {
            room_id: "!general:hs".to_owned(),
        });
        assert_eq!(s.connection, CallConnectionState::DiscoveringFocus);
        assert!(matches!(
            rejoin.effects.as_slice(),
            [RtcEffect::JoinRoomCall { room_id, .. }] if room_id == "!general:hs"
        ));
    }

    #[test]
    fn cold_join_into_server_muted_room_enforces_force_mute_from_first_frame() {
        use crate::protocol::RtcRoomModerationEvent;

        let mut s = test_state();
        assert!(!s.mic_muted);
        assert!(!s.mic_force_muted_by_room);

        // Hydrate server-muted power levels while still IDLE (before JoinCall).
        let hydrate = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!voice:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        assert!(hydrate.state_changed);
        assert!(s.call_muted_rooms.contains("!voice:hs"));
        assert!(!s.call_join_blocked_rooms.contains("!voice:hs"));

        // Cold-join MUST set mic_force_muted_by_room = true and effective_mic_muted() = true
        // IMMEDIATELY (before TransportConnected / mic track publish) without overwriting local mic_muted.
        let join_out = s.reduce_command(RtcCommand::JoinCall {
            room_id: "!voice:hs".to_owned(),
        });
        assert_eq!(s.connection, CallConnectionState::DiscoveringFocus);
        assert!(s.mic_force_muted_by_room);
        assert!(!s.mic_muted);
        assert!(s.effective_mic_muted());
        assert!(!s.ptt_pressed);
        assert_eq!(
            s.call_notice.as_deref(),
            Some(CALL_MUTED_BY_MODERATOR_NOTICE)
        );
        assert!(matches!(
            join_out.effects.as_slice(),
            [RtcEffect::JoinRoomCall { room_id, .. }] if room_id == "!voice:hs"
        ));

        // Unmute, software PTT, OS global PTT, and deafen/undeafen cannot bypass server-mute.
        assert!(s
            .reduce_command(RtcCommand::SetMicMuted(false))
            .effects
            .is_empty());
        assert!(!s.mic_muted);
        assert!(s.effective_mic_muted());
        assert!(s
            .reduce_command(RtcCommand::SetPttPressed(true))
            .effects
            .is_empty());
        assert!(!s.ptt_pressed);
        assert!(
            !s.reduce_internal_event(RtcInternalEvent::PttStateChanged(true))
                .state_changed
        );
        assert!(!s.ptt_pressed);

        let _ = s.reduce_command(RtcCommand::SetDeafened(true));
        let _ = s.reduce_command(RtcCommand::SetDeafened(false));
        assert!(!s.deafened);
        assert!(!s.mic_muted);
        assert!(s.effective_mic_muted());
        assert!(s.mic_force_muted_by_room);

        // Leaving the muted room and joining an unmuted room clears mic_force_muted_by_room.
        let _ = s.reduce_command(RtcCommand::LeaveCall);
        assert!(!s.mic_force_muted_by_room);
        let _ = s.reduce_command(RtcCommand::JoinCall {
            room_id: "!other:hs".to_owned(),
        });
        assert!(!s.mic_force_muted_by_room);
        assert!(s.call_notice.is_none());
    }

    #[test]
    fn remote_participant_disconnected_tracks_departure_and_clears_on_rejoin_newer_member_or_leave()
    {
        let mut s = RtcState::new(HardwareCapabilities::default());
        s.connection = CallConnectionState::Connected;
        s.active_room_id = Some("!voice:hs".to_owned());
        s.local_participant_id = Some("@alice:hs:ADEV".to_owned());

        // Bob connects on two devices; disconnecting one device does NOT mark @bob:hs departed.
        let _ = s.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:hs:BDEV1".to_owned(),
            user_id: "@bob:hs".to_owned(),
            device_id: "BDEV1".to_owned(),
            display_name: Some("Bob".to_owned()),
        });
        let _ = s.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:hs:BDEV2".to_owned(),
            user_id: "@bob:hs".to_owned(),
            device_id: "BDEV2".to_owned(),
            display_name: Some("Bob".to_owned()),
        });
        let _ = s.reduce_internal_event(RtcInternalEvent::RemoteParticipantDisconnected {
            participant_id: "@bob:hs:BDEV1".to_owned(),
            user_id: Some("@bob:hs".to_owned()),
            disconnected_at_ms: 50_000,
        });
        assert!(!s.remote_departed_at_ms.contains_key("@bob:hs"));

        // Disconnecting Bob's last device records departure timestamp.
        let _ = s.reduce_internal_event(RtcInternalEvent::RemoteParticipantDisconnected {
            participant_id: "@bob:hs:BDEV2".to_owned(),
            user_id: Some("@bob:hs".to_owned()),
            disconnected_at_ms: 55_000,
        });
        assert_eq!(s.remote_departed_at_ms.get("@bob:hs"), Some(&55_000));

        // Stale Matrix call.member (`created_ts_ms <= 55_000`) does NOT clear suppression.
        let stale_out = s.reduce_internal_event(RtcInternalEvent::MatrixMembersUpdated(vec![
            crate::signalling::CallMemberRecord {
                user_id: "@bob:hs".to_owned(),
                device_id: "BDEV2".to_owned(),
                state_key: "_@bob:hs_BDEV2_m.call".to_owned(),
                created_ts_ms: 55_000,
                expires_ms: 120_000,
                foci_preferred: vec![],
            },
        ]));
        assert!(!stale_out.state_changed);
        assert_eq!(s.remote_departed_at_ms.get("@bob:hs"), Some(&55_000));

        // Newer Matrix call.member (`created_ts_ms > 55_000`) clears suppression immediately.
        let newer_out = s.reduce_internal_event(RtcInternalEvent::MatrixMembersUpdated(vec![
            crate::signalling::CallMemberRecord {
                user_id: "@bob:hs".to_owned(),
                device_id: "BDEV3".to_owned(),
                state_key: "_@bob:hs_BDEV3_m.call".to_owned(),
                created_ts_ms: 55_001,
                expires_ms: 120_000,
                foci_preferred: vec![],
            },
        ]));
        assert!(newer_out.state_changed);
        assert!(!s.remote_departed_at_ms.contains_key("@bob:hs"));

        // Re-record departure, then LiveKit rejoin clears it immediately.
        let _ = s.reduce_internal_event(RtcInternalEvent::RemoteParticipantDisconnected {
            participant_id: "@carol:hs:CDEV".to_owned(),
            user_id: Some("@carol:hs".to_owned()),
            disconnected_at_ms: 60_000,
        });
        assert_eq!(s.remote_departed_at_ms.get("@carol:hs"), Some(&60_000));
        let _ = s.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@carol:hs:CDEV".to_owned(),
            user_id: "@carol:hs".to_owned(),
            device_id: "CDEV".to_owned(),
            display_name: Some("Carol".to_owned()),
        });
        assert!(!s.remote_departed_at_ms.contains_key("@carol:hs"));

        // Capacity bound evicts oldest departure rather than growing unboundedly.
        for idx in 0..(MAX_REMOTE_DEPARTED_USERS + 10) {
            let _ = s.reduce_internal_event(RtcInternalEvent::RemoteParticipantDisconnected {
                participant_id: format!("@u{idx}:hs:DEV"),
                user_id: Some(format!("@u{idx}:hs")),
                disconnected_at_ms: 100_000 + idx as u64,
            });
        }
        assert_eq!(s.remote_departed_at_ms.len(), MAX_REMOTE_DEPARTED_USERS);
        assert!(!s.remote_departed_at_ms.contains_key("@u0:hs"));

        // Leaving the call clears all departure records.
        let _ = s.reduce_command(RtcCommand::LeaveCall);
        assert!(s.remote_departed_at_ms.is_empty());
    }

    #[test]
    fn update_screenshare_audio_filter_stays_live_without_restarting_video() {
        let mut state = connected_state(HardwareCapabilities {
            encoders: vec![ratrix_media::software_fallback_encoder()],
            ..Default::default()
        });
        let base_cfg = ScreenshareConfig {
            include_system_audio: true,
            audio_filter: ScreenshareAudioFilter::default(),
            ..Default::default()
        };
        let started = state.reduce_command(RtcCommand::StartScreenshare(base_cfg.clone()));
        assert!(matches!(
            started.effects.as_slice(),
            [RtcEffect::StartOrUpdateScreenshare { restart: false, .. }]
        ));
        state.reduce_internal_event(RtcInternalEvent::LocalScreenshareAudioState { active: true });

        // 1. Direct `UpdateScreenshareAudioFilter` emits only `RtcEffect::UpdateScreenshareAudioFilter`
        //    and sanitizes forbidden Ratrix/EasyEffects entries without touching video.
        let incl = ScreenshareAudioFilter {
            mode: ratrix_media::ScreenshareAudioFilterMode::IncludeApps,
            app_ids: vec![
                "Firefox".to_owned(),
                "ratrix".to_owned(),
                "easyeffects".to_owned(),
            ],
        };
        let direct = state.reduce_command(RtcCommand::UpdateScreenshareAudioFilter(incl));
        assert!(direct.state_changed);
        assert_eq!(
            direct.effects,
            vec![RtcEffect::UpdateScreenshareAudioFilter(
                ScreenshareAudioFilter::include(["firefox"])
            )]
        );
        assert!(state.local_screenshare_audio_active);
        assert_eq!(
            state.screenshare_audio_filter,
            ScreenshareAudioFilter::include(["firefox"])
        );
        assert_eq!(
            state
                .active_screenshare
                .as_ref()
                .unwrap()
                .config
                .audio_filter,
            ScreenshareAudioFilter::include(["firefox"])
        );

        // 2. `UpdateScreenshare` with ONLY `audio_filter` changed emits ONLY
        //    `RtcEffect::UpdateScreenshareAudioFilter` (never `StartOrUpdateScreenshare`).
        let via_update = state.reduce_command(RtcCommand::UpdateScreenshare(ScreenshareConfig {
            audio_filter: ScreenshareAudioFilter::exclude(["discord"]),
            ..base_cfg
        }));
        assert!(via_update.state_changed);
        assert_eq!(
            via_update.effects,
            vec![RtcEffect::UpdateScreenshareAudioFilter(
                ScreenshareAudioFilter::exclude(["discord"])
            )]
        );
        assert!(state.local_screenshare_audio_active);
    }

    #[test]
    fn dual_share_live_layout_swap_solo_and_reset_on_stop_or_leave() {
        use ratrix_media::{
            DualShareConfig, DualShareFocusMode, DualShareLayout, DualShareSlot,
            DualShareSlotStatus, PipCorner, PipScale,
        };

        let mut state = connected_state(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![ratrix_media::software_fallback_encoder()],
            ..Default::default()
        });

        let base_cfg = ScreenshareConfig {
            include_system_audio: true,
            dual_share: DualShareConfig {
                enabled: true,
                layout: DualShareLayout::SideBySide,
                focus_mode: DualShareFocusMode::Composite,
                swapped: false,
                slot_a_target_id: Some("window:1:AppA".to_owned()),
                slot_b_target_id: Some("window:2:AppB".to_owned()),
                slot_a_label: Some("AppA".to_owned()),
                slot_b_label: Some("AppB".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        };
        let start = state.reduce_command(RtcCommand::StartScreenshare(base_cfg.clone()));
        assert!(start.state_changed);

        // 1. Live layout switch emits ONLY UpdateDualShareCompositor (zero restart).
        let pip = DualShareLayout::PictureInPicture {
            corner: PipCorner::TopRight,
            scale: PipScale::Medium,
        };
        let out_layout = state.reduce_command(RtcCommand::UpdateDualShareLayout(pip));
        assert!(out_layout.state_changed);
        assert_eq!(
            out_layout.effects,
            vec![RtcEffect::UpdateDualShareCompositor {
                layout: pip,
                focus_mode: DualShareFocusMode::Composite,
                swapped: false,
            }]
        );

        // 2. Live swap emits ONLY UpdateDualShareCompositor with swapped=true.
        let out_swap = state.reduce_command(RtcCommand::SwapDualShareSlots);
        assert!(out_swap.state_changed);
        assert_eq!(
            out_swap.effects,
            vec![RtcEffect::UpdateDualShareCompositor {
                layout: pip,
                focus_mode: DualShareFocusMode::Composite,
                swapped: true,
            }]
        );

        // 3. Live solo emits ONLY UpdateDualShareCompositor with SoloA.
        let out_solo =
            state.reduce_command(RtcCommand::SetDualShareSolo(DualShareFocusMode::SoloA));
        assert!(out_solo.state_changed);
        assert_eq!(
            out_solo.effects,
            vec![RtcEffect::UpdateDualShareCompositor {
                layout: pip,
                focus_mode: DualShareFocusMode::SoloA,
                swapped: true,
            }]
        );

        // 4. UpdateScreenshare with LiveDualLayoutOnly emits ONLY UpdateDualShareCompositor.
        let mut next_cfg = state.active_screenshare.as_ref().unwrap().config.clone();
        next_cfg.dual_share.layout = DualShareLayout::FocusSide;
        next_cfg.dual_share.focus_mode = DualShareFocusMode::Composite;
        let out_update = state.reduce_command(RtcCommand::UpdateScreenshare(next_cfg));
        assert!(out_update.state_changed);
        assert_eq!(
            out_update.effects,
            vec![RtcEffect::UpdateDualShareCompositor {
                layout: DualShareLayout::FocusSide,
                focus_mode: DualShareFocusMode::Composite,
                swapped: true,
            }]
        );

        // 5. Slot pause/replace internal events update active state cleanly.
        let out_status =
            state.reduce_internal_event(RtcInternalEvent::DualShareSlotStatusUpdated {
                slot_a: DualShareSlotStatus::Active,
                slot_b: DualShareSlotStatus::PausedMinimized,
            });
        assert!(out_status.state_changed);
        assert_eq!(
            state
                .active_screenshare
                .as_ref()
                .unwrap()
                .config
                .dual_share
                .slot_b_status,
            DualShareSlotStatus::PausedMinimized
        );

        let out_replace = state.reduce_command(RtcCommand::ReplaceDualShareSlot {
            slot: DualShareSlot::SlotB,
            target_id: Some("window:3:AppC".to_owned()),
            label: Some("AppC".to_owned()),
        });
        assert_eq!(
            out_replace.effects,
            vec![RtcEffect::ReplaceDualShareSlot {
                slot: DualShareSlot::SlotB,
                target_id: Some("window:3:AppC".to_owned()),
                label: Some("AppC".to_owned()),
            }]
        );

        // 6. StopScreenshare and LeaveCall cleanly clear active dual-share state.
        let stop = state.reduce_command(RtcCommand::StopScreenshare);
        assert!(stop.state_changed);
        assert!(state.active_screenshare.is_none());

        state.reduce_command(RtcCommand::StartScreenshare(base_cfg));
        assert!(state.active_screenshare.is_some());
        let leave = state.reduce_command(RtcCommand::LeaveCall);
        assert!(leave.state_changed);
        assert!(state.active_screenshare.is_none());
    }

    #[test]
    fn server_mute_decouples_from_local_mic_muted_for_unmuted_muted_and_deafened_targets() {
        use crate::protocol::RtcRoomModerationEvent;

        let connect = |room_id: &str| -> RtcState {
            let mut s = test_state();
            let _ = s.reduce_command(RtcCommand::JoinCall {
                room_id: room_id.to_owned(),
            });
            s.reduce_internal_event(RtcInternalEvent::TransportConnected {
                room_id: room_id.to_owned(),
                local_participant_id: "@bob:hs:BDEV".to_owned(),
                e2ee_status: CallE2eeStatus::Unencrypted,
            });
            s
        };

        // (a) Locally unmuted -> server-muted -> server-unmuted:
        // `mic_muted` stays `false`, effective gate blocks while server-muted, resumes immediately on unmute.
        let mut s = connect("!voice:hs");
        assert!(!s.mic_muted);
        assert!(!s.mic_force_muted_by_room);
        assert!(!s.effective_mic_muted());

        let mute_out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!voice:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        assert!(s.mic_force_muted_by_room);
        assert!(!s.mic_muted, "server-mute must never flip local mic_muted");
        assert!(s.effective_mic_muted());
        assert!(mute_out.effects.contains(&RtcEffect::ApplyLocalMuteDeafen {
            mic_muted: false,
            deafened: false,
            server_muted: true,
        }));

        let unmute_out = s.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!voice:hs".to_owned(),
                local_power_level: 0,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        assert!(!s.mic_force_muted_by_room);
        assert!(
            !s.mic_muted,
            "server-unmute must leave local mic_muted=false"
        );
        assert!(!s.effective_mic_muted());
        assert_eq!(
            unmute_out.effects,
            vec![RtcEffect::ApplyLocalMuteDeafen {
                mic_muted: false,
                deafened: false,
                server_muted: false,
            }]
        );

        // (b) Locally muted (`mic_muted=true`) -> server-muted -> server-unmuted:
        // `mic_muted` MUST stay `true` (never force-unmuted!) and outbound audio remains muted.
        let mut s_muted = connect("!voice:hs");
        let _ = s_muted.reduce_command(RtcCommand::SetMicMuted(true));
        assert!(s_muted.mic_muted);
        let _ = s_muted.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!voice:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        assert!(s_muted.mic_force_muted_by_room);
        assert!(s_muted.mic_muted);
        assert!(s_muted.effective_mic_muted());

        let unmute_muted = s_muted.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!voice:hs".to_owned(),
                local_power_level: 0,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        assert!(!s_muted.mic_force_muted_by_room);
        assert!(
            s_muted.mic_muted,
            "server-unmute must NEVER force-unmute a locally muted user"
        );
        assert!(s_muted.effective_mic_muted());
        assert_eq!(
            unmute_muted.effects,
            vec![RtcEffect::ApplyLocalMuteDeafen {
                mic_muted: true,
                deafened: false,
                server_muted: false,
            }]
        );

        // (c) Target deafened -> server-muted -> server-unmuted -> undeafened:
        // `mic_muted_before_deafen` and `mic_muted` remain intact for both initial states.
        for initially_muted in [false, true] {
            let mut sd = connect("!voice:hs");
            if initially_muted {
                let _ = sd.reduce_command(RtcCommand::SetMicMuted(true));
            }
            let _ = sd.reduce_command(RtcCommand::SetDeafened(true));
            assert!(sd.deafened);
            assert!(sd.mic_muted);
            assert_eq!(sd.mic_muted_before_deafen, Some(initially_muted));

            let _ = sd.reduce_command(RtcCommand::EnforceRoomModeration(
                RtcRoomModerationEvent::PowerLevelsUpdated {
                    room_id: "!voice:hs".to_owned(),
                    local_power_level: -1,
                    events_default: 0,
                    call_member_level: -1,
                },
            ));
            assert!(sd.mic_force_muted_by_room);
            assert_eq!(sd.mic_muted_before_deafen, Some(initially_muted));
            assert!(sd.effective_mic_muted());

            let _ = sd.reduce_command(RtcCommand::EnforceRoomModeration(
                RtcRoomModerationEvent::PowerLevelsUpdated {
                    room_id: "!voice:hs".to_owned(),
                    local_power_level: 0,
                    events_default: 0,
                    call_member_level: -1,
                },
            ));
            assert!(!sd.mic_force_muted_by_room);
            assert!(sd.deafened);
            assert!(sd.mic_muted);
            assert_eq!(sd.mic_muted_before_deafen, Some(initially_muted));
            assert!(sd.effective_mic_muted());

            let _ = sd.reduce_command(RtcCommand::SetDeafened(false));
            assert!(!sd.deafened);
            assert_eq!(sd.mic_muted, initially_muted);
            assert_eq!(sd.mic_muted_before_deafen, None);
            assert_eq!(sd.effective_mic_muted(), initially_muted);
        }

        // Also: deafened -> server-muted -> undeafened (still server-muted) -> server-unmuted:
        // restores pre-deafen `mic_muted=false` cleanly without leaking audio during server-mute.
        let mut sd2 = connect("!voice:hs");
        let _ = sd2.reduce_command(RtcCommand::SetDeafened(true));
        let _ = sd2.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!voice:hs".to_owned(),
                local_power_level: -1,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        let _ = sd2.reduce_command(RtcCommand::SetDeafened(false));
        assert!(!sd2.deafened);
        assert!(!sd2.mic_muted);
        assert!(sd2.mic_force_muted_by_room);
        assert!(sd2.effective_mic_muted());
        let _ = sd2.reduce_command(RtcCommand::EnforceRoomModeration(
            RtcRoomModerationEvent::PowerLevelsUpdated {
                room_id: "!voice:hs".to_owned(),
                local_power_level: 0,
                events_default: 0,
                call_member_level: -1,
            },
        ));
        assert!(!sd2.mic_force_muted_by_room);
        assert!(!sd2.mic_muted);
        assert!(!sd2.effective_mic_muted());
    }
}
