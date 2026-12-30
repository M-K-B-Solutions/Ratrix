//! Bounded channel protocol enums (`RtcCommand`, `RtcEvent`, `RtcEffect`, `RtcInternalEvent`)
//! connecting `ratrix-ui` (GPUI foreground) and `ratrix-rtc` (background Tokio runtime).

use std::{collections::HashMap, sync::Arc};

use ratrix_media::{
    AudioLevel, DualShareFocusMode, DualShareLayout, DualShareSlot, DualShareSlotStatus,
    FrameReceiver, RawVideoFrame, ScreenshareAudioFilter,
};

use crate::{
    encoder::{FrameRatePreset, ResolutionPreset, ResolvedScreensharePlan, ScreenshareConfig},
    mixer::{AudioTrackRole, ParticipantVolumeOverride},
    signalling::{CallMemberRecord, LivekitFocusSpec},
    soundboard::SoundboardPlayPayload,
    state::RtcState,
    telemetry::{CallE2eeStatus, CallTelemetry},
    voice::{VoiceInputMode, VoiceProfile},
};

/// Bounded channel capacity for foreground -> RTC actor commands.
pub const RTC_COMMAND_CHANNEL_CAPACITY: usize = 128;

/// Bounded channel capacity for RTC actor -> foreground UI events.
pub const RTC_EVENT_CHANNEL_CAPACITY: usize = 256;

/// Bounded channel capacity for internal RTC worker events (signalling / transport / timers).
pub const RTC_INTERNAL_EVENT_CAPACITY: usize = 512;

/// Non-blocking foreground UI handle for dispatching [`RtcCommand`]s and receiving [`RtcEvent`]s.
#[derive(Clone)]
pub struct RtcUiBridge {
    pub cmd_tx: flume::Sender<RtcCommand>,
    pub evt_rx: flume::Receiver<RtcEvent>,
}

impl RtcUiBridge {
    /// Non-blocking command dispatch suitable for GPUI click and hotkey callbacks.
    pub fn send(&self, cmd: RtcCommand) {
        if let Err(err) = self.cmd_tx.try_send(cmd) {
            tracing::warn!(
                ?err,
                "Dropped RtcCommand because bounded RTC command channel is full or closed"
            );
        }
    }
}

/// Background Tokio actor endpoints for `ratrix-rtc`.
pub struct RtcWorkerEndpoints {
    pub cmd_rx: flume::Receiver<RtcCommand>,
    pub evt_tx: flume::Sender<RtcEvent>,
}

/// Creates a bounded [`RtcUiBridge`] / [`RtcWorkerEndpoints`] pair.
pub fn create_rtc_bridge() -> (RtcUiBridge, RtcWorkerEndpoints) {
    let (cmd_tx, cmd_rx) = flume::bounded(RTC_COMMAND_CHANNEL_CAPACITY);
    let (evt_tx, evt_rx) = flume::bounded(RTC_EVENT_CHANNEL_CAPACITY);
    (
        RtcUiBridge { cmd_tx, evt_rx },
        RtcWorkerEndpoints { cmd_rx, evt_tx },
    )
}

/// Authoritative Matrix room membership / power-level update delivered to `RtcActor`
/// for immediate mid-call enforcement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RtcRoomModerationEvent {
    /// Local user's `m.room.member` in `room_id` transitioned to `Leave` or `Ban`.
    MembershipRevoked {
        room_id: String,
        banned: bool,
        reason: Option<String>,
    },
    /// Another user redacted or cleared the local user's active MatrixRTC `call.member` state event.
    CallMembershipRedacted {
        room_id: String,
        moderator_id: String,
        reason: Option<String>,
    },
    /// Authoritative local power levels updated in `room_id`.
    PowerLevelsUpdated {
        room_id: String,
        local_power_level: i64,
        events_default: i64,
        call_member_level: i64,
    },
}

/// Commands dispatched non-blockingly from `ratrix-ui` (or tests) into `RtcActor`.
#[derive(Debug, Clone, PartialEq)]
pub enum RtcCommand {
    JoinCall {
        room_id: String,
    },
    ForceJoinCall {
        room_id: String,
    },
    CancelTakeoverPrompt,
    DismissCallNotice,
    LeaveCall,
    SetMicMuted(bool),
    SetDeafened(bool),
    SetVoiceProfile(VoiceProfile),
    SetVoiceInputMode(VoiceInputMode),
    SetAudioInputDevice(Option<String>),
    SetAudioOutputDevice(Option<String>),
    /// Direct software/UI PTT press/release override (in addition to `GlobalPttBackend`).
    SetPttPressed(bool),
    StartScreenshare(ScreenshareConfig),
    UpdateScreenshare(ScreenshareConfig),
    StopScreenshare,
    SetScreenshareAudioEnabled {
        enabled: bool,
    },
    /// Updates the active screenshare per-app audio filter (`ExcludeApps` / `IncludeApps`)
    /// in place without tearing down or restarting video capture/encoding.
    UpdateScreenshareAudioFilter(ScreenshareAudioFilter),
    /// Updates the active Dual-App compositor layout live with zero capture/encoder restart.
    UpdateDualShareLayout(DualShareLayout),
    /// Swaps Slot A <-> Slot B live in the Dual-App compositor with zero capture/encoder restart.
    SwapDualShareSlots,
    /// Switches Dual-App focus mode (`Composite`, `SoloA`, `SoloB`) live without capture teardown.
    SetDualShareSolo(DualShareFocusMode),
    /// Replaces a single Dual-App capture slot (`SlotA` or `SlotB`) live without tearing down the
    /// other slot, compositor, encoder, or LiveKit video track.
    ReplaceDualShareSlot {
        slot: DualShareSlot,
        target_id: Option<String>,
        label: Option<String>,
    },
    /// Toggles zero-copy/zero-overhead cloning of local screenshare frames for UI preview.
    SetLocalScreensharePreviewEnabled(bool),
    /// Pauses or resumes ONLY remote screenshare video subscriptions while hidden in the tray.
    /// Voice audio, remote screenshare audio, and local screenshares remain uninterrupted.
    SetTrayVideoPaused(bool),
    /// Reclaims OS heap memory after closing to the system tray.
    TrimForTray,
    /// Subscribes or unsubscribes a remote participant's screenshare video AND screenshare audio
    /// publications without disconnecting from the call or affecting normal microphone voice audio.
    SetRemoteScreenshareWatching {
        participant_id: String,
        video_track_id: String,
        subscribed: bool,
    },
    /// Reports rendered viewport visibility and quantized dimensions for a subscribed remote
    /// screenshare video track without unsubscribing it.
    UpdateRemoteVideoViewport {
        participant_id: String,
        track_id: String,
        visible: bool,
        width: u32,
        height: u32,
    },
    /// Controls whether newly published remote screenshare video + `ScreenshareAudio` tracks are
    /// automatically subscribed. Does not interrupt already-watched streams or manually stopped ones.
    SetAutoWatchScreenshares(bool),
    /// Enables continuous 20 Hz `MicLevelUpdated` emission while Audio Settings or a mic test
    /// is visible; when false, only first-frame and gate-open edge updates are emitted.
    SetMicMeterStreaming(bool),
    /// Toggles private in-call microphone testing (suppresses outbound voice transmission,
    /// publishes ephemeral `testing_mic` state to call peers, and optionally opens local
    /// echo-excluded loopback playback).
    SetMicTestingState {
        active: bool,
        loopback: bool,
    },
    SetParticipantVoiceVolume {
        participant_id: String,
        volume: f32,
    },
    SetParticipantVoiceMuted {
        participant_id: String,
        muted: bool,
    },
    SetParticipantStreamVolume {
        participant_id: String,
        stream: AudioTrackRole,
        gain: f32,
    },
    SetParticipantStreamMuted {
        participant_id: String,
        stream: AudioTrackRole,
        muted: bool,
    },
    ResetParticipantVolumes {
        participant_id: String,
    },
    HydrateParticipantVolumes {
        overrides: HashMap<String, ParticipantVolumeOverride>,
    },
    PlaySoundboardClip {
        url: String,
        shortcode: String,
    },
    SetSoundboardMasterVolume(f32),
    SetParticipantSoundboardMuted {
        user_id: String,
        muted: bool,
    },
    DismissError,
    /// Replaces the actor's host [`ratrix_media::HardwareCapabilities`] once the host has
    /// lazily reconciled them against the `libwebrtc` runtime encoder list (P01 T1-1), so later
    /// screenshare validation sees exactly the startup-era reconciled capabilities.
    UpdateHardwareCapabilities(ratrix_media::HardwareCapabilities),
    /// Enforces Matrix room membership or power-level moderation changes immediately on the
    /// active LiveKit call and rejoin gating state.
    EnforceRoomModeration(RtcRoomModerationEvent),
    Shutdown,
}

/// Events pushed from `RtcActor` (Tokio) to `ratrix-ui` (GPUI foreground).
pub enum RtcEvent {
    StateChanged(Arc<RtcState>),
    TelemetryTick(CallTelemetry),
    MicLevelUpdated {
        level: AudioLevel,
        gate_open: bool,
    },
    /// Hands off a bounded drop-oldest `RawVideoFrame` receiver directly to a `VideoViewport`.
    RemoteVideoTrackAttached {
        participant_id: String,
        track_id: String,
        frames: FrameReceiver<RawVideoFrame>,
    },
    RemoteVideoTrackDetached {
        participant_id: String,
        track_id: String,
    },
    /// Attaches the local screenshare preview receiver (zero extra encodes; `Arc`-shared with encoder pump).
    LocalScreensharePreviewAttached {
        frames: FrameReceiver<Arc<RawVideoFrame>>,
    },
    LocalScreensharePreviewDetached,
    SoundboardPlayReceived {
        sender_participant_id: String,
        sender_user_id: String,
        url: String,
        shortcode: String,
        is_local: bool,
    },
    SoundboardPacketRejected {
        sender_participant_id: Option<String>,
        reason: String,
    },
    /// Authoritative remote participant joined the active SFU call.
    ParticipantJoined {
        participant_id: String,
    },
    /// Authoritative remote participant left the active SFU call.
    ParticipantLeft {
        participant_id: String,
    },
    CallNotice {
        room_id: String,
        message: String,
    },
    ErrorOccurred {
        scope: String,
        message: String,
    },
}

impl std::fmt::Debug for RtcEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StateChanged(_) => f.debug_tuple("StateChanged").field(&"<RtcState>").finish(),
            Self::TelemetryTick(t) => f.debug_tuple("TelemetryTick").field(t).finish(),
            Self::MicLevelUpdated { level, gate_open } => f
                .debug_struct("MicLevelUpdated")
                .field("level", level)
                .field("gate_open", gate_open)
                .finish(),
            Self::RemoteVideoTrackAttached {
                participant_id,
                track_id,
                ..
            } => f
                .debug_struct("RemoteVideoTrackAttached")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .finish(),
            Self::RemoteVideoTrackDetached {
                participant_id,
                track_id,
            } => f
                .debug_struct("RemoteVideoTrackDetached")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .finish(),
            Self::LocalScreensharePreviewAttached { .. } => {
                f.debug_struct("LocalScreensharePreviewAttached").finish()
            }
            Self::LocalScreensharePreviewDetached => f.write_str("LocalScreensharePreviewDetached"),
            Self::SoundboardPlayReceived {
                sender_participant_id,
                sender_user_id,
                url,
                shortcode,
                is_local,
            } => f
                .debug_struct("SoundboardPlayReceived")
                .field("sender_participant_id", sender_participant_id)
                .field("sender_user_id", sender_user_id)
                .field("url", url)
                .field("shortcode", shortcode)
                .field("is_local", is_local)
                .finish(),
            Self::SoundboardPacketRejected {
                sender_participant_id,
                reason,
            } => f
                .debug_struct("SoundboardPacketRejected")
                .field("sender_participant_id", sender_participant_id)
                .field("reason", reason)
                .finish(),
            Self::ParticipantJoined { participant_id } => f
                .debug_struct("ParticipantJoined")
                .field("participant_id", participant_id)
                .finish(),
            Self::ParticipantLeft { participant_id } => f
                .debug_struct("ParticipantLeft")
                .field("participant_id", participant_id)
                .finish(),
            Self::CallNotice { room_id, message } => f
                .debug_struct("CallNotice")
                .field("room_id", room_id)
                .field("message", message)
                .finish(),
            Self::ErrorOccurred { scope, message } => f
                .debug_struct("ErrorOccurred")
                .field("scope", scope)
                .field("message", message)
                .finish(),
        }
    }
}

/// Declarative side-effect intents produced by pure `RtcState` reductions for `RtcActor` to run.
#[derive(Debug, Clone, PartialEq)]
pub enum RtcEffect {
    JoinRoomCall {
        room_id: String,
        voice_profile: VoiceProfile,
        voice_input_mode: VoiceInputMode,
        force_takeover: bool,
    },
    LeaveRoomCall,
    ForceDisconnectCall {
        room_id: String,
        notice: String,
    },
    UpdateMicrophoneProcessing {
        profile: VoiceProfile,
    },
    UpdateVoiceInputMode {
        mode: VoiceInputMode,
    },
    RebindAudioInputDevice {
        device: Option<String>,
    },
    RebindAudioOutputDevice {
        device: Option<String>,
    },
    SetPttGate {
        pressed: bool,
    },
    ApplyLocalMuteDeafen {
        mic_muted: bool,
        deafened: bool,
        server_muted: bool,
    },
    StartOrUpdateScreenshare {
        plan: Box<ResolvedScreensharePlan>,
        restart: bool,
    },
    /// Updates the active screenshare encode worker's target resolution/FPS in place without
    /// restarting OS capture or unpublishing/republishing the LiveKit track.
    UpdateScreenshareVideoParams {
        resolution: ResolutionPreset,
        fps: FrameRatePreset,
    },
    StopScreenshare,
    SetScreenshareAudioEnabled {
        enabled: bool,
    },
    /// Updates the active screenshare audio capture filter in place without restarting video.
    UpdateScreenshareAudioFilter(ScreenshareAudioFilter),
    /// Updates the active Dual-App compositor layout, focus mode, and swap flag atomically.
    UpdateDualShareCompositor {
        layout: DualShareLayout,
        focus_mode: DualShareFocusMode,
        swapped: bool,
    },
    /// Replaces one capture slot inside the active Dual-App compositor without restarting video.
    ReplaceDualShareSlot {
        slot: DualShareSlot,
        target_id: Option<String>,
        label: Option<String>,
    },
    SetLocalScreensharePreviewEnabled(bool),
    SetTrayVideoPaused(bool),
    TrimForTray,
    SetRemoteScreenshareWatching {
        participant_id: String,
        video_track_id: String,
        subscribed: bool,
    },
    UpdateRemoteVideoViewport {
        participant_id: String,
        track_id: String,
        visible: bool,
        width: u32,
        height: u32,
    },
    ApplyMicTestingState {
        active: bool,
        loopback: bool,
    },
    SyncPlaybackMixerState,
    PublishSoundboardPlay {
        payload: SoundboardPlayPayload,
    },
    ShutdownActor,
}

/// Normalized internal facts fed into `RtcState::reduce_internal_event` by async workers.
#[derive(Debug, Clone, PartialEq)]
pub enum RtcInternalEvent {
    FocusDiscovered {
        room_id: String,
        focus: LivekitFocusSpec,
    },
    TransportConnected {
        room_id: String,
        local_participant_id: String,
        e2ee_status: CallE2eeStatus,
    },
    TransportReconnecting,
    TransportReconnected,
    TransportDisconnected {
        reason: Option<String>,
    },
    MatrixMembersUpdated(Vec<CallMemberRecord>),
    RemoteParticipantConnected {
        participant_id: String,
        user_id: String,
        device_id: String,
        display_name: Option<String>,
    },
    RemoteParticipantDisconnected {
        participant_id: String,
        user_id: Option<String>,
        disconnected_at_ms: u64,
    },
    RemoteScreenshareVideoState {
        participant_id: String,
        active: bool,
    },
    RemoteScreenshareVideoPublicationState {
        participant_id: String,
        track_ids: Vec<String>,
        subscribed: bool,
    },
    RemoteScreenshareAudioPublicationState {
        participant_id: String,
        track_ids: Vec<String>,
        subscribed: bool,
    },
    RemoteScreenshareAudioState {
        participant_id: String,
        active: bool,
    },
    MicUnavailableChanged {
        warning: Option<String>,
    },
    RemoteMicTestState {
        participant_id: String,
        testing_mic: bool,
    },
    LocalScreenshareAudioState {
        active: bool,
    },
    ScreensharePlanResolved {
        plan: ResolvedScreensharePlan,
    },
    DualShareSlotStatusUpdated {
        slot_a: DualShareSlotStatus,
        slot_b: DualShareSlotStatus,
    },
    DualShareSlotReplaced {
        slot: DualShareSlot,
        target_id: Option<String>,
        label: Option<String>,
    },
    RemoteParticipantSpeaking {
        participant_id: String,
        speaking: bool,
    },
    RemoteParticipantMicMuted {
        participant_id: String,
        muted: bool,
    },
    E2eeStatusUpdated {
        status: CallE2eeStatus,
        verified_peers: Vec<(String, String)>,
    },
    TelemetryUpdated(CallTelemetry),
    PttStateChanged(bool),
    ScreenshareFailed {
        message: String,
    },
    CallTakeoverConfirmationRequired {
        room_id: String,
        other_device_ids: Vec<String>,
        message: String,
    },
    CallYieldedToOtherDevice {
        room_id: String,
        new_device_id: String,
        message: String,
    },
    Error {
        scope: String,
        message: String,
        fatal: bool,
    },
}

/// Deterministic output of a pure `RtcState` reduction step.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RtcReduceOutcome {
    pub state_changed: bool,
    pub effects: Vec<RtcEffect>,
    pub edge_events: Vec<(String, String)>,
}

impl RtcReduceOutcome {
    #[inline]
    pub fn noop() -> Self {
        Self::default()
    }

    #[inline]
    pub fn changed() -> Self {
        Self {
            state_changed: true,
            effects: Vec::new(),
            edge_events: Vec::new(),
        }
    }

    #[inline]
    pub fn with_effect(state_changed: bool, effect: RtcEffect) -> Self {
        Self {
            state_changed,
            effects: vec![effect],
            edge_events: Vec::new(),
        }
    }
}
