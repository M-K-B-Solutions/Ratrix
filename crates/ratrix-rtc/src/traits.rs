//! Clean OS- and network-agnostic trait abstractions for MatrixRTC signalling, JWT exchange,
//! LiveKit media transport, and local audio capture/playback.

use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
};

use ratrix_media::{AudioChannels, FrameReceiver, FrameSender, RawAudioFrame, RawVideoFrame};
use zeroize::Zeroize;

use crate::{
    encoder::{FrameRatePreset, ResolutionPreset, ResolvedScreensharePlan},
    error::RtcError,
    mixer::AudioTrackRole,
    signalling::{
        CallMemberRecord, EncryptionKeysPayload, LivekitFocusSpec, OpenIdTokenPayload,
        SfuTokenRequest, SfuTokenResponse,
    },
    telemetry::RawTransportStats,
    voice::VoiceProfile,
};

/// Normalized MatrixRTC signalling events received from the Matrix sync loop.
#[derive(Clone, PartialEq, Eq)]
pub enum SignallingEvent {
    /// Updated snapshot of `org.matrix.msc3401.call.member` entries in the active call room.
    MembersSnapshot {
        room_id: String,
        members: Vec<CallMemberRecord>,
    },
    /// Olm-verified `io.element.call.encryption_keys` event received from a peer device.
    /// Implementors MUST reject and drop any unencrypted to-device event before emitting this.
    EncryptedCallKeysReceived {
        sender_user_id: String,
        payload: EncryptionKeysPayload,
    },
}

impl std::fmt::Debug for SignallingEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MembersSnapshot { room_id, members } => f
                .debug_struct("MembersSnapshot")
                .field("room_id", room_id)
                .field("member_count", &members.len())
                .finish(),
            Self::EncryptedCallKeysReceived {
                sender_user_id,
                payload,
            } => f
                .debug_struct("EncryptedCallKeysReceived")
                .field("sender_user_id", sender_user_id)
                .field("payload", payload)
                .finish(),
        }
    }
}

/// Active MatrixRTC room signalling subscription handle (drops event handlers on drop/teardown).
pub struct SignallingSubscription {
    pub events: flume::Receiver<SignallingEvent>,
    cleanup: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl SignallingSubscription {
    pub fn new(
        events: flume::Receiver<SignallingEvent>,
        cleanup: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        Self {
            events,
            cleanup: std::sync::Mutex::new(cleanup),
        }
    }
}

impl Drop for SignallingSubscription {
    fn drop(&mut self) {
        if let Ok(mut guard) = self.cleanup.lock() {
            if let Some(cleanup) = guard.take() {
                cleanup();
            }
        }
    }
}

/// MatrixRTC signalling abstraction (MSC4143 membership + MSC4140 delayed leave + OpenID + Olm keys).
pub trait MatrixRtcSignalling: Send + Sync + 'static {
    fn local_identity(&self) -> impl Future<Output = Result<(String, String), RtcError>> + Send;

    /// Returns whether the target Matrix room has E2EE enabled (`m.room.encryption`).
    ///
    /// Defaults to `true` (fail-closed) so encrypted calls are never silently downgraded to
    /// plaintext if a signalling backend cannot determine room encryption state.
    fn is_room_encrypted(
        &self,
        _room_id: &str,
    ) -> impl Future<Output = Result<bool, RtcError>> + Send {
        async { Ok(true) }
    }

    fn discover_livekit_foci(
        &self,
    ) -> impl Future<Output = Result<Vec<LivekitFocusSpec>, RtcError>> + Send;

    fn fetch_room_members(
        &self,
        room_id: &str,
    ) -> impl Future<Output = Result<Vec<CallMemberRecord>, RtcError>> + Send;

    fn publish_membership(
        &self,
        room_id: &str,
        foci_preferred: Vec<LivekitFocusSpec>,
        created_ts_ms: Option<u64>,
        expires_ms: u64,
    ) -> impl Future<Output = Result<(), RtcError>> + Send;

    fn clear_membership(&self, room_id: &str) -> impl Future<Output = Result<(), RtcError>> + Send;

    /// Returns whether the homeserver advertises MSC4140 delayed events support
    /// (`unstable_features["org.matrix.msc4140"] == true` in `/_matrix/client/versions`).
    ///
    /// Defaults to `true` for test doubles that control MSC4140 behavior directly via
    /// [`Self::schedule_delayed_leave`] returning `Ok(Some(...))` vs `Ok(None)`.
    fn supports_delayed_leave(&self) -> impl Future<Output = bool> + Send {
        async { true }
    }

    /// Cancels stale pending MSC4140 delayed leaves targeting our own `(room_id, state_key)`.
    ///
    /// Defaults to a no-op for signalling backends without MSC4140 support.
    fn cancel_stale_delayed_leaves(
        &self,
        _room_id: &str,
        _state_key: &str,
    ) -> impl Future<Output = Result<usize, RtcError>> + Send {
        async { Ok(0) }
    }

    /// Schedules an MSC4140 delayed empty leave state event; returns `Ok(None)` if unsupported.
    fn schedule_delayed_leave(
        &self,
        room_id: &str,
        delay_ms: u64,
    ) -> impl Future<Output = Result<Option<String>, RtcError>> + Send;

    fn restart_delayed_leave(
        &self,
        delay_id: &str,
    ) -> impl Future<Output = Result<(), RtcError>> + Send;

    fn cancel_delayed_leave(
        &self,
        delay_id: &str,
    ) -> impl Future<Output = Result<(), RtcError>> + Send;

    fn request_openid_token(
        &self,
    ) -> impl Future<Output = Result<OpenIdTokenPayload, RtcError>> + Send;

    /// Guard 1: Ensures peer device keys are queried before encrypting via `vodozemac` Olm `to_device`.
    fn send_encrypted_call_keys(
        &self,
        room_id: &str,
        recipients: &[(String, String)],
        payload: &EncryptionKeysPayload,
    ) -> impl Future<Output = Result<Vec<(String, String)>, RtcError>> + Send;

    fn subscribe_signalling_events(
        &self,
        room_id: &str,
    ) -> impl Future<Output = Result<SignallingSubscription, RtcError>> + Send;
}

/// Exchanges a Matrix OpenID token with `lk-jwt-service` (`POST /sfu/get`) for a LiveKit SFU JWT.
pub trait SfuJwtExchanger: Send + Sync + 'static {
    fn exchange_openid_for_jwt(
        &self,
        service_url: &str,
        request: &SfuTokenRequest,
    ) -> impl Future<Output = Result<SfuTokenResponse, RtcError>> + Send;
}

/// Request passed to [`RtcTransport::connect`].
#[derive(Clone)]
pub struct ConnectRequest {
    pub sfu_url: String,
    pub jwt: String,
    pub local_sfu_identity: String,
    /// Enables LiveKit AES-GCM per-participant frame and data-channel E2EE (`true` for encrypted
    /// Matrix rooms; `false` for unencrypted rooms so Element Web / Element Call interoperate).
    pub enable_e2ee: bool,
    pub local_key_index: u8,
    pub local_key: Vec<u8>,
}

impl std::fmt::Debug for ConnectRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectRequest")
            .field("sfu_url", &self.sfu_url)
            .field("jwt", &"[REDACTED]")
            .field("local_sfu_identity", &self.local_sfu_identity)
            .field("enable_e2ee", &self.enable_e2ee)
            .field("local_key_index", &self.local_key_index)
            .field("local_key_len", &self.local_key.len())
            .field("local_key", &"[REDACTED]")
            .finish()
    }
}

impl Drop for ConnectRequest {
    fn drop(&mut self) {
        self.jwt.zeroize();
        self.local_key.zeroize();
    }
}

/// Parameters for publishing a local screenshare video stream.
pub struct ScreenshareVideoPublishSpec {
    pub plan: ResolvedScreensharePlan,
    pub frames: FrameReceiver<Arc<RawVideoFrame>>,
}

/// Parameters for publishing a local `SCREEN_SHARE_AUDIO` stream.
pub struct ScreenshareAudioPublishSpec {
    pub frames: FrameReceiver<RawAudioFrame>,
}

/// Events emitted by an active [`RtcTransportSession`].
pub enum TransportEvent {
    Reconnecting,
    Reconnected,
    Disconnected {
        reason: Option<String>,
    },
    ParticipantConnected {
        participant_id: String,
        display_name: Option<String>,
    },
    ParticipantDisconnected {
        participant_id: String,
    },
    RemoteAudioTrackPublished {
        participant_id: String,
        track_id: String,
        role: AudioTrackRole,
    },
    RemoteAudioTrackUnpublished {
        participant_id: String,
        track_id: String,
        role: AudioTrackRole,
    },
    RemoteAudioTrackSubscribed {
        participant_id: String,
        track_id: String,
        role: AudioTrackRole,
        frames: FrameReceiver<RawAudioFrame>,
    },
    RemoteAudioTrackUnsubscribed {
        participant_id: String,
        track_id: String,
        role: AudioTrackRole,
    },
    RemoteVideoTrackPublished {
        participant_id: String,
        track_id: String,
    },
    RemoteVideoTrackUnpublished {
        participant_id: String,
        track_id: String,
    },
    RemoteVideoTrackSubscribed {
        participant_id: String,
        track_id: String,
        frames: FrameReceiver<RawVideoFrame>,
    },
    RemoteVideoTrackUnsubscribed {
        participant_id: String,
        track_id: String,
    },
    ParticipantSpeakingChanged {
        participant_id: String,
        speaking: bool,
    },
    TrackMuteChanged {
        participant_id: String,
        role: AudioTrackRole,
        muted: bool,
    },
    E2eeTrackStateChanged {
        participant_id: String,
        track_id: String,
        encrypted_ok: bool,
        state_label: String,
    },
    DataPacketReceived {
        participant_id: Option<String>,
        topic: Option<String>,
        payload: Vec<u8>,
        reliable: bool,
        was_encrypted: bool,
    },
    /// The outbound local screenshare-audio pump stopped (e.g. `capture_frame` failed), so the
    /// actor must end screenshare audio instead of leaving the UI stuck on `[AUDIO: ON]`.
    LocalScreenshareAudioEnded {
        reason: Option<String>,
    },
}

impl std::fmt::Debug for TransportEvent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reconnecting => write!(f, "Reconnecting"),
            Self::Reconnected => write!(f, "Reconnected"),
            Self::Disconnected { reason } => f
                .debug_struct("Disconnected")
                .field("reason", reason)
                .finish(),
            Self::ParticipantConnected {
                participant_id,
                display_name,
            } => f
                .debug_struct("ParticipantConnected")
                .field("participant_id", participant_id)
                .field("display_name", display_name)
                .finish(),
            Self::ParticipantDisconnected { participant_id } => f
                .debug_struct("ParticipantDisconnected")
                .field("participant_id", participant_id)
                .finish(),
            Self::RemoteAudioTrackPublished {
                participant_id,
                track_id,
                role,
            } => f
                .debug_struct("RemoteAudioTrackPublished")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .field("role", role)
                .finish(),
            Self::RemoteAudioTrackUnpublished {
                participant_id,
                track_id,
                role,
            } => f
                .debug_struct("RemoteAudioTrackUnpublished")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .field("role", role)
                .finish(),
            Self::RemoteAudioTrackSubscribed {
                participant_id,
                track_id,
                role,
                ..
            } => f
                .debug_struct("RemoteAudioTrackSubscribed")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .field("role", role)
                .finish(),
            Self::RemoteAudioTrackUnsubscribed {
                participant_id,
                track_id,
                role,
            } => f
                .debug_struct("RemoteAudioTrackUnsubscribed")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .field("role", role)
                .finish(),
            Self::RemoteVideoTrackPublished {
                participant_id,
                track_id,
            } => f
                .debug_struct("RemoteVideoTrackPublished")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .finish(),
            Self::RemoteVideoTrackUnpublished {
                participant_id,
                track_id,
            } => f
                .debug_struct("RemoteVideoTrackUnpublished")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .finish(),
            Self::RemoteVideoTrackSubscribed {
                participant_id,
                track_id,
                ..
            } => f
                .debug_struct("RemoteVideoTrackSubscribed")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .finish(),
            Self::RemoteVideoTrackUnsubscribed {
                participant_id,
                track_id,
            } => f
                .debug_struct("RemoteVideoTrackUnsubscribed")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .finish(),
            Self::ParticipantSpeakingChanged {
                participant_id,
                speaking,
            } => f
                .debug_struct("ParticipantSpeakingChanged")
                .field("participant_id", participant_id)
                .field("speaking", speaking)
                .finish(),
            Self::TrackMuteChanged {
                participant_id,
                role,
                muted,
            } => f
                .debug_struct("TrackMuteChanged")
                .field("participant_id", participant_id)
                .field("role", role)
                .field("muted", muted)
                .finish(),
            Self::E2eeTrackStateChanged {
                participant_id,
                track_id,
                encrypted_ok,
                state_label,
            } => f
                .debug_struct("E2eeTrackStateChanged")
                .field("participant_id", participant_id)
                .field("track_id", track_id)
                .field("encrypted_ok", encrypted_ok)
                .field("state_label", state_label)
                .finish(),
            Self::DataPacketReceived {
                participant_id,
                topic,
                payload,
                reliable,
                was_encrypted,
            } => f
                .debug_struct("DataPacketReceived")
                .field("participant_id", participant_id)
                .field("topic", topic)
                .field("payload_len", &payload.len())
                .field("reliable", reliable)
                .field("was_encrypted", was_encrypted)
                .finish(),
            Self::LocalScreenshareAudioEnded { reason } => f
                .debug_struct("LocalScreenshareAudioEnded")
                .field("reason", reason)
                .finish(),
        }
    }
}

/// Factory connecting to a LiveKit SFU room with per-participant E2EE enabled.
pub trait RtcTransport: Send + Sync + 'static {
    fn connect(
        &self,
        req: ConnectRequest,
    ) -> impl Future<
        Output = Result<
            (
                Box<dyn RtcTransportSession>,
                flume::Receiver<TransportEvent>,
            ),
            RtcError,
        >,
    > + Send;
}

/// Active SFU session interface (LiveKit or in-memory mock for deterministic actor unit tests).
pub trait RtcTransportSession: Send + Sync {
    fn local_identity(&self) -> &str;

    fn is_e2ee_enabled(&self) -> bool;

    fn is_data_encryption_enabled(&self) -> bool;

    fn set_participant_key<'a>(
        &'a self,
        participant_identity: &'a str,
        key_index: u8,
        key: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>>;

    fn ratchet_local_key<'a>(
        &'a self,
        key_index: u8,
        new_key: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>>;

    fn publish_microphone(
        &mut self,
        profile: VoiceProfile,
    ) -> Pin<Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>>;

    fn set_microphone_muted(
        &mut self,
        muted: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>>;

    fn unpublish_microphone(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>>;

    fn publish_screenshare_video(
        &mut self,
        spec: ScreenshareVideoPublishSpec,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>>;

    fn unpublish_screenshare_video(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>>;

    /// Updates the live screenshare encode worker's target resolution and FPS in place without
    /// restarting OS capture or unpublishing/republishing the LiveKit track.
    fn update_screenshare_video_params(
        &self,
        _resolution: ResolutionPreset,
        _fps: FrameRatePreset,
    ) {
    }

    /// Requests an immediate re-submission of the most recent local screenshare video frame
    /// so late-joining viewers receive an IDR keyframe even when the shared source is static.
    fn trigger_screenshare_keyframe_refresh(&self) {}

    fn publish_screenshare_audio(
        &mut self,
        spec: ScreenshareAudioPublishSpec,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>>;

    fn unpublish_screenshare_audio(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>>;

    /// Updates SFU subscription state for a remote participant's published track.
    ///
    /// Defaults to a no-op `Ok(())` so deterministic in-memory test mocks stay unchanged.
    fn set_remote_track_subscribed<'a>(
        &'a self,
        _participant_id: &'a str,
        _track_id: &'a str,
        _subscribed: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    /// Reports rendered viewport visibility (`set_enabled`) and dimensions
    /// (`update_video_dimensions`) for a subscribed remote video publication without ever
    /// unsubscribing it.
    fn update_remote_video_viewport<'a>(
        &'a self,
        _participant_id: &'a str,
        _track_id: &'a str,
        _visible: bool,
        _width: u32,
        _height: u32,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
        Box::pin(async { Ok(()) })
    }

    /// Updates whether inbound remote video `inbound-rtp` stats should be extracted during
    /// [`Self::collect_stats`] (skipped while no remote video track is subscribed).
    fn set_inbound_video_stats_enabled(&self, _enabled: bool) {}

    fn collect_stats(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>;

    /// Reliable data-channel publishing hook (used by Phase 4 MSC4577 encrypted soundboard).
    fn send_encrypted_data(
        &self,
        topic: String,
        payload: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>>;

    /// Sends ephemeral reliable in-call signaling data (`m.ratrix.mic_test`, etc.).
    ///
    /// Encrypted calls strictly delegate to [`Self::send_encrypted_data`]; unencrypted calls
    /// may send plaintext reliable data packets on the transport.
    fn send_ephemeral_data(
        &self,
        topic: String,
        payload: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        self.send_encrypted_data(topic, payload)
    }

    fn disconnect(&mut self) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>>;
}

/// Active local microphone capture session yielding canonical `48 kHz` [`RawAudioFrame`]s.
pub struct LocalMicSession {
    frames: Option<FrameReceiver<RawAudioFrame>>,
    stopper: Option<Box<dyn AudioDeviceStopper>>,
}

impl LocalMicSession {
    pub fn new(frames: FrameReceiver<RawAudioFrame>, stopper: Box<dyn AudioDeviceStopper>) -> Self {
        Self {
            frames: Some(frames),
            stopper: Some(stopper),
        }
    }

    /// Takes ownership of the single-consumer microphone [`FrameReceiver`].
    pub fn take_receiver(&mut self) -> Option<FrameReceiver<RawAudioFrame>> {
        self.frames.take()
    }

    pub async fn stop(&mut self) {
        if let Some(mut s) = self.stopper.take() {
            s.stop_async().await;
        }
    }
}

impl Drop for LocalMicSession {
    fn drop(&mut self) {
        if let Some(s) = self.stopper.take() {
            s.signal_stop();
        }
    }
}

/// Active local speaker/headphone playback sink accepting canonical `48 kHz` stereo [`RawAudioFrame`]s.
pub struct LocalPlaybackSession {
    pub frames: FrameSender<RawAudioFrame>,
    stopper: Option<Box<dyn AudioDeviceStopper>>,
    output_muted: Arc<AtomicBool>,
    callback_count: Arc<AtomicU64>,
    has_active_cues: Arc<AtomicBool>,
}

impl LocalPlaybackSession {
    pub fn new(frames: FrameSender<RawAudioFrame>, stopper: Box<dyn AudioDeviceStopper>) -> Self {
        Self::with_telemetry(
            frames,
            stopper,
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub fn with_output_mute_flag(
        frames: FrameSender<RawAudioFrame>,
        stopper: Box<dyn AudioDeviceStopper>,
        output_muted: Arc<AtomicBool>,
    ) -> Self {
        Self::with_telemetry(
            frames,
            stopper,
            output_muted,
            Arc::new(AtomicU64::new(0)),
            Arc::new(AtomicBool::new(false)),
        )
    }

    pub fn with_telemetry(
        frames: FrameSender<RawAudioFrame>,
        stopper: Box<dyn AudioDeviceStopper>,
        output_muted: Arc<AtomicBool>,
        callback_count: Arc<AtomicU64>,
        has_active_cues: Arc<AtomicBool>,
    ) -> Self {
        Self {
            frames,
            stopper: Some(stopper),
            output_muted,
            callback_count,
            has_active_cues,
        }
    }

    #[inline]
    pub fn set_output_muted(&self, muted: bool) {
        self.output_muted.store(muted, Ordering::Release);
    }

    #[inline]
    pub fn is_output_muted(&self) -> bool {
        self.output_muted.load(Ordering::Acquire)
    }

    /// Monotonic count of OS audio playback callbacks executed by this session (wait-free).
    #[inline]
    pub fn callback_count(&self) -> u64 {
        self.callback_count.load(Ordering::Acquire)
    }

    /// Returns `true` while any cue is queued or actively mixing inside this session's
    /// `LocalCueMixer` (wait-free, cleared inside the RT audio callback once finished).
    #[inline]
    pub fn has_active_cues(&self) -> bool {
        self.has_active_cues.load(Ordering::Acquire)
    }

    pub async fn stop(&mut self) {
        if let Some(mut s) = self.stopper.take() {
            s.stop_async().await;
        }
    }
}

impl Drop for LocalPlaybackSession {
    fn drop(&mut self) {
        if let Some(s) = self.stopper.take() {
            s.signal_stop();
        }
    }
}

/// Object-safe non-blocking stopper for OS audio streams.
pub trait AudioDeviceStopper: Send + Sync {
    fn signal_stop(&self);
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

/// Local microphone capture and playback output abstraction (`cpal` in production, [`NullAudioDevice`] in CI/E2E).
pub trait LocalAudioDevice: Send + Sync + 'static {
    fn set_input_device(&self, _device: Option<String>) {}

    fn set_output_device(&self, _device: Option<String>) {}

    /// Returns `true` for real hardware backends where unexpected stream exit should surface as a
    /// non-fatal `ErrorOccurred` event to the UI.
    fn reports_device_loss(&self) -> bool {
        false
    }

    /// Updates whether WebRTC AEC3 processing is requested for microphone capture.
    fn set_aec_enabled(&self, _enabled: bool) {}

    /// Updates whether in-call microphone test/loopback is active (bypasses and resets AEC3).
    fn set_mic_testing_active(&self, _active: bool) {}

    /// Attaches or clears the lock-free mono 48 kHz far-end reverse reference ring for AEC3.
    #[cfg(feature = "audio-io")]
    fn set_aec_reverse_ref(&self, _consumer: Option<rtrb::Consumer<f32>>) {}

    /// Attaches or clears the post-ring AEC3 reverse-reference producer and optional soundboard tap
    /// consumer driven directly from the hardware playback callback.
    #[cfg(feature = "audio-io")]
    fn set_aec_playback_reverse_bus(
        &self,
        _reverse_prod: Option<rtrb::Producer<f32>>,
        _soundboard_tap_rx: Option<rtrb::Consumer<f32>>,
    ) {
    }

    fn start_mic_capture(
        &self,
        channels: AudioChannels,
    ) -> impl Future<Output = Result<LocalMicSession, RtcError>> + Send;

    fn start_playback_output(
        &self,
    ) -> impl Future<Output = Result<LocalPlaybackSession, RtcError>> + Send;

    /// Opens an auxiliary playback output stream (e.g., mic test loopback) that MUST NOT register
    /// in the device's `LocalCueProducerSlot` so it can never hijack in-call UI cues.
    fn start_playback_output_unregistered(
        &self,
    ) -> impl Future<Output = Result<LocalPlaybackSession, RtcError>> + Send {
        self.start_playback_output()
    }
}

/// Headless no-op [`LocalAudioDevice`] for unit tests and Docker E2E tests without sound cards.
#[derive(Debug, Default, Clone, Copy)]
pub struct NullAudioDevice;

struct NoopAudioStopper;
impl AudioDeviceStopper for NoopAudioStopper {
    fn signal_stop(&self) {}
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async {})
    }
}

impl LocalAudioDevice for NullAudioDevice {
    async fn start_mic_capture(
        &self,
        _channels: AudioChannels,
    ) -> Result<LocalMicSession, RtcError> {
        let (_tx, rx) = ratrix_media::frame_channel(16);
        Ok(LocalMicSession::new(rx, Box::new(NoopAudioStopper)))
    }

    async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
        let (tx, rx) = ratrix_media::frame_channel(16);
        // Drain frames on a lightweight task so senders don't stall or count drops unexpectedly.
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        Ok(LocalPlaybackSession::new(tx, Box::new(NoopAudioStopper)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signalling::EncodedMediaKey;

    #[test]
    fn connect_request_and_signalling_event_redact_secrets_in_debug() {
        let req = ConnectRequest {
            sfu_url: "wss://livekit.example.org".to_owned(),
            jwt: "eyJhbGciOiJIUzI1NiJ9.super_secret_jwt_token.sig".to_owned(),
            local_sfu_identity: "@alice:matrix.org:DEV1".to_owned(),
            enable_e2ee: true,
            local_key_index: 2,
            local_key: vec![0xA5; 32],
        };
        let req_dbg = format!("{req:?}");
        assert!(!req_dbg.contains("super_secret_jwt_token"));
        assert!(!req_dbg.contains("165"));
        assert!(req_dbg.contains("[REDACTED]"));

        let ev = SignallingEvent::EncryptedCallKeysReceived {
            sender_user_id: "@bob:matrix.org".to_owned(),
            payload: EncryptionKeysPayload {
                room_id: Some("!r:matrix.org".to_owned()),
                call_id: String::new(),
                device_id: "BDEV".to_owned(),
                sent_ts: Some(123),
                keys: vec![EncodedMediaKey {
                    index: 0,
                    key: "SUPER_SECRET_KEY_MATERIAL".to_owned(),
                }],
            },
        };
        let ev_dbg = format!("{ev:?}");
        assert!(!ev_dbg.contains("SUPER_SECRET_KEY_MATERIAL"));
        assert!(ev_dbg.contains("[REDACTED]"));
    }
}
