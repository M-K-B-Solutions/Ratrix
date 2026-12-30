//! Background Tokio `RtcActor` multiplexing UI commands, MatrixRTC signalling, LiveKit events,
//! global Push-to-Talk, independent audio mixing, and 1 Hz telemetry over bounded channels.

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ratrix_media::{
    frame_channel, AudioChannels, FrameReceiver, FrameSender, GlobalPttBackend, GlobalPttSession,
    HardwareProbe, PttEvent, PttShortcutSpec, RawAudioFrame, RawVideoFrame,
    CANONICAL_AUDIO_SAMPLE_RATE_HZ, DEFAULT_VIDEO_QUEUE_CAPACITY,
};
use tokio::task::JoinHandle;

use crate::{
    encoder::{build_software_fallback_plan, ResolvedScreensharePlan},
    error::RtcError,
    mixer::{
        AudioMixer, AudioTrackRole, MixerGainInput, ParticipantGainSlots, ParticipantVolumeOverride,
    },
    protocol::{RtcEffect, RtcEvent, RtcInternalEvent, RtcWorkerEndpoints},
    signalling::{
        derive_sfu_identity, detect_same_user_call_takeover, elect_active_focus,
        extract_jwt_subject, find_active_other_own_devices, format_call_member_state_key,
        parse_sfu_identity, CallMemberRecord, EncryptionKeysPayload, LivekitFocusSpec,
        ParticipantKeyRing, SfuMemberClaim, SfuTokenRequest, DEFAULT_MATRIX_RTC_SLOT_ID,
        MAX_ENCRYPTION_KEYS_PER_PAYLOAD, ROOM_CALL_ID,
    },
    soundboard::{
        evaluate_incoming_soundboard_packet, SoundboardRateLimiter, SoundboardRejectReason,
        SOUNDBOARD_DATA_TOPIC,
    },
    state::{
        CallConnectionState, RtcState, CALL_ACTIVE_ON_OTHER_DEVICE_WARNING,
        CALL_MOVED_TO_OTHER_DEVICE_NOTICE,
    },
    telemetry::{CallE2eeStatus, TelemetryAggregator},
    traits::{
        ConnectRequest, LocalAudioDevice, LocalMicSession, LocalPlaybackSession,
        MatrixRtcSignalling, RtcTransport, RtcTransportSession, ScreenshareAudioPublishSpec,
        ScreenshareVideoPublishSpec, SfuJwtExchanger, SignallingEvent, SignallingSubscription,
        TransportEvent,
    },
    voice::{
        encode_mic_test_signal, parse_mic_test_signal, SmoothGateProcessor, VoiceGate,
        VoiceInputMode, VoiceProfile, MIC_TEST_DATA_TOPIC,
    },
};

const DELAYED_LEAVE_TIMEOUT_MS: u64 = 15_000;
const DELAYED_LEAVE_HEARTBEAT_SECS: u64 = 5;
/// Active `call.member` TTL when MSC4140 delayed leave is active (30 min: crashes clear in 15 s
/// via MSC4140 with zero state-DAG bloat).
const MSC4140_MEMBERSHIP_EXPIRES_MS: u64 = 1_800_000; // 30 minutes
const MSC4140_MEMBERSHIP_RENEWAL_SECS: u64 = MSC4140_MEMBERSHIP_EXPIRES_MS / 2 / 1_000; // 15 minutes
/// Short fallback `call.member` TTL when the homeserver does not support MSC4140 delayed events.
const FALLBACK_MEMBERSHIP_EXPIRES_MS: u64 = 120_000; // 2 minutes
const FALLBACK_MEMBERSHIP_RENEWAL_SECS: u64 = 60; // 60 seconds
/// Bounded timeout for flushing `call.member` `{}` retraction + MSC4140 cancel on leave/shutdown.
const CALL_RETRACTION_FLUSH_TIMEOUT: Duration = Duration::from_millis(1_500);
const TELEMETRY_INTERVAL_SECS: u64 = 1;
/// Bounded retry cadence (ticks at the 1 Hz telemetry rate) for pending local E2EE key delivery.
const LOCAL_KEY_RETRY_INTERVAL_SECS: u64 = 3;
/// Bounded backoff schedule (3 s, 6 s, 12 s) for active-call E2EE recovery piggybacked on the 1 Hz
/// `telemetry_tick` loop (zero new timers or background tasks).
const E2EE_RECOVERY_BACKOFFS: [Duration; 3] = [
    Duration::from_secs(3),
    Duration::from_secs(6),
    Duration::from_secs(12),
];
const E2EE_RECOVERY_MAX_ATTEMPTS: u8 = 3;
/// Republish local `m.call.member` during E2EE recovery if it is missing or within 30 s of expiry.
const E2EE_RECOVERY_EXPIRY_MARGIN_MS: u64 = 30_000;
const MIXER_TICK_MS: u64 = 10;
const STEREO_10MS_SAMPLES: usize = (CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize / 100) * 2;
/// Caps per-track mixer buffering to 120 ms of stereo audio so slight clock drift never builds latency.
const MAX_MIXER_LEFTOVER_STEREO_SAMPLES: usize = STEREO_10MS_SAMPLES * 12;
const MIC_METER_THROTTLE_MS: u64 = 50;
const RTC_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const TASK_JOIN_TIMEOUT: Duration = Duration::from_secs(2);
const LOCAL_PREVIEW_MIN_INTERVAL: Duration = Duration::from_nanos(1_000_000_000 / 15);
/// Delay before a follow-up OS heap trim after stopping shares, detaching remote video, or
/// leaving a call so async WebRTC SDP/codec teardown and `wgpu_atlas`'s 2 s recycle sweep finish.
const DELAYED_HEAP_TRIM_DELAY: Duration = Duration::from_millis(2_500);
/// Shorter follow-up delay after close-to-tray so async `WgpuContext` and core cache drops finish.
const TRAY_FOLLOWUP_HEAP_TRIM_DELAY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeapTrimScope {
    ActiveCall,
    IdleOrTray,
}

impl HeapTrimScope {
    const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (Self::IdleOrTray, _) | (_, Self::IdleOrTray) => Self::IdleOrTray,
            (Self::ActiveCall, Self::ActiveCall) => Self::ActiveCall,
        }
    }
}

type DelayedHeapTrimSlot = Option<(Pin<Box<tokio::time::Sleep>>, HeapTrimScope)>;

#[inline]
fn schedule_delayed_heap_trim(
    slot: &mut DelayedHeapTrimSlot,
    delay: Duration,
    scope: HeapTrimScope,
) {
    let target = tokio::time::Instant::now() + delay;
    let merged_scope = slot.as_ref().map_or(scope, |(_, prev)| prev.merge(scope));
    if let Some((existing, existing_scope)) = slot.as_mut() {
        *existing_scope = merged_scope;
        if existing.deadline() >= target {
            return;
        }
    }
    *slot = Some((Box::pin(tokio::time::sleep_until(target)), merged_scope));
}
/// Maximum number of Olm-verified incoming call keys held temporarily while awaiting `m.call.member`
/// or LiveKit `ParticipantConnected` confirmation.
const MAX_PENDING_UNCONFIRMED_CALL_KEYS: usize = 32;
/// Maximum lifetime for an unconfirmed incoming call key before it is discarded.
const PENDING_UNCONFIRMED_CALL_KEY_TTL_MS: u64 = 30_000;

struct PendingUnconfirmedCallKey {
    payload: EncryptionKeysPayload,
    received_at_ms: u64,
}

#[inline]
fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Stoppable capture handle yielded by [`ScreenshareCaptureProvider::start_capture`].
pub trait ScreenshareCaptureStopper: Send + Sync {
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;

    /// Updates an active screenshare audio capture stream's per-app filter in place without
    /// restarting video or audio capture (no-op for video stoppers).
    fn update_audio_filter(&self, _filter: &ratrix_media::ScreenshareAudioFilter) {}

    /// Updates the live Dual-App compositor layout, focus mode, and swap flag atomically without
    /// restarting capture, encoder, or LiveKit tracks (no-op in single-app mode).
    fn update_dual_share_state(
        &self,
        _layout: ratrix_media::DualShareLayout,
        _focus_mode: ratrix_media::DualShareFocusMode,
        _swapped: bool,
    ) {
    }

    /// Updates the live Dual-App compositor output resolution/FPS in place without restarting
    /// capture or tracks (no-op in single-app mode).
    fn update_dual_share_video_params(
        &self,
        _resolution: crate::encoder::ResolutionPreset,
        _fps: crate::encoder::FrameRatePreset,
    ) {
    }

    /// Replaces a single Dual-App capture slot (`SlotA` or `SlotB`) live without tearing down the
    /// other slot, compositor, encoder, or LiveKit track.
    fn replace_dual_share_slot(
        &self,
        _slot: ratrix_media::DualShareSlot,
        _target_id: Option<String>,
        _fps: u32,
    ) -> Pin<Box<dyn Future<Output = Result<Option<String>, RtcError>> + Send + '_>> {
        Box::pin(async { Ok(None) })
    }
}

/// Scope emitted on `RtcEvent::ErrorOccurred` when screenshare audio fails to start or ends
/// unexpectedly (video-only fallback).
pub const SCREENSHARE_AUDIO_ERROR_SCOPE: &str = "screenshare_audio";
/// Scope emitted on `RtcEvent::ErrorOccurred` when screenshare audio started in degraded mode
/// (e.g. Windows 10 build `< 20348` full system loopback fallback while audio is actively streaming).
pub const SCREENSHARE_AUDIO_DEGRADED_SCOPE: &str = "screenshare_audio_degraded";

/// Active isolated screenshare audio capture stream + independent stopper.
pub struct CapturedScreenshareAudio {
    pub frames: FrameReceiver<RawAudioFrame>,
    pub stopper: Option<Box<dyn ScreenshareCaptureStopper>>,
    pub ended: Option<flume::Receiver<Option<String>>>,
    pub warning: Option<String>,
}

impl CapturedScreenshareAudio {
    pub fn with_ended(mut self, ended: Option<flume::Receiver<Option<String>>>) -> Self {
        self.ended = ended;
        self
    }

    pub fn with_warning(mut self, warning: Option<String>) -> Self {
        self.warning = warning;
        self
    }
}

/// Active screenshare raw video + optional isolated `SCREEN_SHARE_AUDIO` capture streams.
pub struct CapturedScreenshareStreams {
    pub video: FrameReceiver<RawVideoFrame>,
    pub audio: Option<FrameReceiver<RawAudioFrame>>,
    pub stopper: Option<Box<dyn ScreenshareCaptureStopper>>,
    pub audio_stopper: Option<Box<dyn ScreenshareCaptureStopper>>,
    pub audio_ended: Option<flume::Receiver<Option<String>>>,
    pub audio_warning: Option<String>,
    pub dual_slot_status: Option<
        flume::Receiver<(
            ratrix_media::DualShareSlotStatus,
            ratrix_media::DualShareSlotStatus,
        )>,
    >,
}

impl CapturedScreenshareStreams {
    pub fn new(
        video: FrameReceiver<RawVideoFrame>,
        audio: Option<FrameReceiver<RawAudioFrame>>,
        stopper: Option<Box<dyn ScreenshareCaptureStopper>>,
    ) -> Self {
        Self {
            video,
            audio,
            stopper,
            audio_stopper: None,
            audio_ended: None,
            audio_warning: None,
            dual_slot_status: None,
        }
    }

    pub fn with_audio_stopper(
        mut self,
        stopper: Option<Box<dyn ScreenshareCaptureStopper>>,
    ) -> Self {
        self.audio_stopper = stopper;
        self
    }

    pub fn with_audio_ended(mut self, ended: Option<flume::Receiver<Option<String>>>) -> Self {
        self.audio_ended = ended;
        self
    }

    pub fn with_audio_warning(mut self, warning: Option<String>) -> Self {
        self.audio_warning = warning;
        self
    }

    pub fn with_dual_slot_status(
        mut self,
        dual_slot_status: Option<
            flume::Receiver<(
                ratrix_media::DualShareSlotStatus,
                ratrix_media::DualShareSlotStatus,
            )>,
        >,
    ) -> Self {
        self.dual_slot_status = dual_slot_status;
        self
    }
}

/// OS/test bridge supplying raw captured screenshare video and system/app audio frames into `RtcActor`.
pub trait ScreenshareCaptureProvider: Send + Sync + 'static {
    fn start_capture(
        &self,
        plan: &ResolvedScreensharePlan,
    ) -> impl Future<Output = Result<CapturedScreenshareStreams, RtcError>> + Send;

    fn start_audio_capture(
        &self,
    ) -> impl Future<Output = Result<CapturedScreenshareAudio, RtcError>> + Send {
        async {
            Err(RtcError::AudioDevice(
                "screenshare audio capture not supported by this provider".to_owned(),
            ))
        }
    }
}

/// Null/headless [`ScreenshareCaptureProvider`] returning an error if screenshare is requested
/// without a configured capture source.
#[derive(Debug, Default, Clone, Copy)]
pub struct UnavailableScreenshareProvider;

impl ScreenshareCaptureProvider for UnavailableScreenshareProvider {
    async fn start_capture(
        &self,
        _plan: &ResolvedScreensharePlan,
    ) -> Result<CapturedScreenshareStreams, RtcError> {
        Err(RtcError::Transport(
            "no screenshare capture provider configured".to_owned(),
        ))
    }
}

struct PendingScreenshareStreams {
    video: FrameReceiver<RawVideoFrame>,
    audio: Option<FrameReceiver<RawAudioFrame>>,
}

/// Pre-wired channel-backed [`ScreenshareCaptureProvider`] for tests, E2E, and UI-started captures.
#[derive(Clone, Default)]
pub struct ChannelScreenshareProvider {
    pending: Arc<StdMutex<Option<PendingScreenshareStreams>>>,
    pending_audio: Arc<StdMutex<Option<FrameReceiver<RawAudioFrame>>>>,
}

impl ChannelScreenshareProvider {
    pub fn new(
        video: FrameReceiver<RawVideoFrame>,
        audio: Option<FrameReceiver<RawAudioFrame>>,
    ) -> Self {
        Self {
            pending: Arc::new(StdMutex::new(Some(PendingScreenshareStreams {
                video,
                audio,
            }))),
            pending_audio: Arc::new(StdMutex::new(None)),
        }
    }

    pub fn set_streams(
        &self,
        video: FrameReceiver<RawVideoFrame>,
        audio: Option<FrameReceiver<RawAudioFrame>>,
    ) {
        *lock_unpoisoned(&self.pending) = Some(PendingScreenshareStreams { video, audio });
    }

    pub fn set_audio_stream(&self, audio: FrameReceiver<RawAudioFrame>) {
        *lock_unpoisoned(&self.pending_audio) = Some(audio);
    }
}

impl ScreenshareCaptureProvider for ChannelScreenshareProvider {
    async fn start_capture(
        &self,
        _plan: &ResolvedScreensharePlan,
    ) -> Result<CapturedScreenshareStreams, RtcError> {
        let PendingScreenshareStreams { video, audio } =
            lock_unpoisoned(&self.pending).take().ok_or_else(|| {
                RtcError::Transport("no pending screenshare frame receivers available".to_owned())
            })?;
        Ok(CapturedScreenshareStreams::new(video, audio, None))
    }

    async fn start_audio_capture(&self) -> Result<CapturedScreenshareAudio, RtcError> {
        let frames = lock_unpoisoned(&self.pending_audio).take().ok_or_else(|| {
            RtcError::AudioDevice(
                "no pending screenshare audio frame receiver available".to_owned(),
            )
        })?;
        Ok(CapturedScreenshareAudio {
            frames,
            stopper: None,
            ended: None,
            warning: None,
        })
    }
}

/// Optional runtime overrides for `run_rtc_actor` (global PTT + synthetic mic feed for tests).
pub struct RtcActorOptions<P, C> {
    pub ptt_backend: Option<Arc<P>>,
    pub ptt_shortcut: PttShortcutSpec,
    pub screenshare_provider: Arc<C>,
    /// Optional externally supplied mic receiver (used in headless/E2E tests instead of `cpal`).
    pub override_mic_rx: Option<FrameReceiver<RawAudioFrame>>,
    /// Optional shared reverse-reference tap receiving mono 48 kHz soundboard PCM for AEC3.
    #[cfg(feature = "audio-io")]
    pub soundboard_reverse_tap: Option<crate::soundboard_output::SoundboardReverseTap>,
}

impl<C: ScreenshareCaptureProvider> RtcActorOptions<NoopPttBackend, C> {
    pub fn with_screenshare(screenshare_provider: Arc<C>) -> Self {
        Self {
            ptt_backend: None,
            ptt_shortcut: PttShortcutSpec {
                id: "ratrix-ptt".to_owned(),
                description: "Ratrix Push-to-Talk".to_owned(),
                preferred_trigger: None,
            },
            screenshare_provider,
            override_mic_rx: None,
            #[cfg(feature = "audio-io")]
            soundboard_reverse_tap: None,
        }
    }

    #[cfg(feature = "audio-io")]
    pub fn with_soundboard_reverse_tap(
        mut self,
        tap: crate::soundboard_output::SoundboardReverseTap,
    ) -> Self {
        self.soundboard_reverse_tap = Some(tap);
        self
    }
}

/// No-op [`GlobalPttBackend`] used when PTT is not wired or in headless tests.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopPttBackend;

impl GlobalPttBackend for NoopPttBackend {
    async fn start(
        &self,
        _shortcut: PttShortcutSpec,
    ) -> Result<GlobalPttSession, ratrix_media::MediaError> {
        Err(ratrix_media::MediaError::Unsupported(
            "global PTT backend not configured".to_owned(),
        ))
    }
}

enum MixerTrackCmd {
    Add {
        participant_id: String,
        track_id: String,
        role: AudioTrackRole,
        frames: FrameReceiver<RawAudioFrame>,
        gain_slots: Arc<ParticipantGainSlots>,
    },
    Remove {
        participant_id: String,
        track_id: String,
        role: AudioTrackRole,
    },
    RemoveParticipant(String),
}

#[derive(Default)]
struct SharedMixerGains {
    deafened: AtomicBool,
    slots_by_user: StdMutex<HashMap<String, Arc<ParticipantGainSlots>>>,
}

impl SharedMixerGains {
    fn set_deafened(&self, deafened: bool) {
        self.deafened.store(deafened, Ordering::Release);
    }

    fn is_deafened(&self) -> bool {
        self.deafened.load(Ordering::Acquire)
    }

    fn get_or_create_slots(
        &self,
        canonical_key: &str,
        ov: ParticipantVolumeOverride,
        deafened: bool,
    ) -> Arc<ParticipantGainSlots> {
        let mut guard = lock_unpoisoned(&self.slots_by_user);
        if let Some(existing) = guard.get(canonical_key) {
            existing.update(ov, deafened);
            Arc::clone(existing)
        } else {
            let created = Arc::new(ParticipantGainSlots::new(ov, deafened));
            guard.insert(canonical_key.to_owned(), Arc::clone(&created));
            created
        }
    }

    fn sync_from_state(&self, state: &RtcState) {
        let deafened = state.deafened;
        self.set_deafened(deafened);
        let mut guard = lock_unpoisoned(&self.slots_by_user);
        for (user_key, slots) in guard.iter() {
            let ov = state.volume_override_for_identity(user_key);
            slots.update(ov, deafened);
        }
        for pid in state.participants.keys() {
            let user_key = state.resolve_volume_key(pid);
            let ov = state.volume_override_for_identity(pid);
            if let Some(slots) = guard.get(&user_key) {
                slots.update(ov, deafened);
            } else {
                guard.insert(user_key, Arc::new(ParticipantGainSlots::new(ov, deafened)));
            }
        }
    }

    fn clear_slots(&self) {
        let mut guard = lock_unpoisoned(&self.slots_by_user);
        guard.clear();
        guard.shrink_to_fit();
    }
}

struct ActiveCallRuntime {
    room_id: String,
    room_encrypted: bool,
    local_user_id: String,
    local_device_id: String,
    local_sfu_identity: String,
    focus: LivekitFocusSpec,
    created_ts_ms: u64,
    membership_ttl_ms: u64,
    local_joined_ts_ms: u64,
    own_server_ts_anchored: bool,
    initial_own_ts_ms: Option<u64>,
    min_takeover_baseline_ts_ms: u64,
    delayed_leave_id: Option<String>,
    heartbeat_task: Option<JoinHandle<()>>,
    mic_pump_task: Option<JoinHandle<()>>,
    mic_sfu_tx_slot: Arc<StdMutex<Option<FrameSender<RawAudioFrame>>>>,
    pending_mic_profile_republish: Option<VoiceProfile>,
    mixer_task: Option<JoinHandle<()>>,
    mixer_cmd_tx: flume::Sender<MixerTrackCmd>,
    mic_session: Option<LocalMicSession>,
    mic_loopback_session: Option<LocalPlaybackSession>,
    mic_loopback_tx_slot: Arc<StdMutex<Option<FrameSender<RawAudioFrame>>>>,
    last_published_testing_mic: bool,
    playback_session: Option<LocalPlaybackSession>,
    playback_tx_slot: Arc<StdMutex<Option<FrameSender<RawAudioFrame>>>>,
    screenshare_stopper: Option<Box<dyn ScreenshareCaptureStopper>>,
    screenshare_audio_stopper: Option<Box<dyn ScreenshareCaptureStopper>>,
    screenshare_audio_watch_task: Option<JoinHandle<()>>,
    dual_slot_status_rx: Option<
        flume::Receiver<(
            ratrix_media::DualShareSlotStatus,
            ratrix_media::DualShareSlotStatus,
        )>,
    >,
    local_screenshare_audio_published: bool,
    screenshare_generation: u64,
    screenshare_tee_task: Option<JoinHandle<()>>,
    local_preview_attached: bool,
    published_remote_video_tracks: HashMap<String, BTreeSet<String>>,
    remote_video_tracks: HashMap<String, BTreeSet<String>>,
    unsubscribed_remote_video_tracks: BTreeSet<(String, String)>,
    published_remote_screenshare_audio_tracks: HashMap<String, BTreeSet<String>>,
    remote_screenshare_audio_tracks: HashMap<String, BTreeSet<String>>,
    unsubscribed_remote_screenshare_audio_tracks: BTreeSet<(String, String)>,
    requested_watch_video_tracks: BTreeSet<(String, String)>,
    requested_watch_audio_tracks: BTreeSet<(String, String)>,
    tray_paused_video_tracks: BTreeSet<(String, String)>,
    signalling_sub: Option<SignallingSubscription>,
    transport_rx: Option<flume::Receiver<TransportEvent>>,
    session: Option<Box<dyn RtcTransportSession>>,
    key_ring: ParticipantKeyRing,
    members: Vec<CallMemberRecord>,
    pending_unconfirmed_keys: HashMap<(String, String), PendingUnconfirmedCallKey>,
    e2ee_track_errors: HashMap<String, String>,
    e2ee_error_since: HashMap<String, Instant>,
    e2ee_recovery_state: Option<(u8, Instant)>,
    e2ee_verified_tracks: usize,
    #[cfg(feature = "audio-io")]
    aec_cleanup: Option<Box<dyn FnOnce() + Send + Sync>>,
}

/// Runs the background Tokio `RtcActor` loop, bridging `RtcCommand` / `RtcEvent` with
/// `ratrix-ui` and coordinating MatrixRTC signalling, LiveKit E2EE, audio DSP/mixing, and telemetry.
pub async fn run_rtc_actor<S, J, T, A, H, P, C>(
    endpoints: RtcWorkerEndpoints,
    signalling: Arc<S>,
    jwt_exchanger: Arc<J>,
    transport: Arc<T>,
    audio_device: Arc<A>,
    hardware_probe: Arc<H>,
    options: RtcActorOptions<P, C>,
) where
    S: MatrixRtcSignalling,
    J: SfuJwtExchanger,
    T: RtcTransport,
    A: LocalAudioDevice,
    H: HardwareProbe + 'static,
    P: GlobalPttBackend,
    C: ScreenshareCaptureProvider,
{
    #[cfg(any(feature = "livekit-transport", feature = "matrix-signalling"))]
    crate::tls::ensure_rustls_crypto_provider();

    let hardware = hardware_probe.probe();
    let mut state = RtcState::new(hardware);
    let voice_gate = Arc::new(StdMutex::new(VoiceGate::new(state.voice_input_mode)));
    let mute_deafen = Arc::new(StdMutex::new((
        state.mic_muted,
        state.deafened,
        state.mic_force_muted_by_room,
    )));
    let mic_testing_active = Arc::new(AtomicBool::new(false));
    let mic_meter_detail_active = Arc::new(AtomicBool::new(false));
    let shared_mixer = Arc::new(SharedMixerGains::default());
    let mut telemetry_agg = TelemetryAggregator::new();
    let mut soundboard_limiter = SoundboardRateLimiter::default();
    let mut active: Option<ActiveCallRuntime> = None;
    let mut ptt_session: Option<GlobalPttSession> = None;
    let mut override_mic_rx = options.override_mic_rx;
    #[cfg(feature = "audio-io")]
    let soundboard_reverse_tap = options.soundboard_reverse_tap;
    // Local screenshare preview defaults to enabled (`true`) on share start;
    // toggling to `false` immediately stops cloning RawVideoFrames in the tee.
    let local_preview_enabled = Arc::new(AtomicBool::new(true));
    let (screenshare_ended_tx, screenshare_ended_rx) = flume::bounded::<u64>(4);
    let (screenshare_audio_ended_tx, screenshare_audio_ended_rx) =
        flume::bounded::<(u64, Option<String>)>(4);
    // Only create a 1 Hz telemetry interval while a call is active so idle CPU wakeups are zero.
    let mut telemetry_tick: Option<tokio::time::Interval> = None;
    let mut delayed_heap_trim: DelayedHeapTrimSlot = None;
    let mut tray_video_paused = false;
    let mut telemetry_log_tick: u64 = 0;
    let mut local_key_retry_counter: u64 = 0;

    loop {
        tokio::select! {
            biased;
            cmd_res = endpoints.cmd_rx.recv_async() => {
                match cmd_res {
                    Ok(cmd) => {
                        let is_stop_share = matches!(cmd, crate::protocol::RtcCommand::StopScreenshare);
                        if is_stop_share {
                            tracing::info!(
                                had_active_share = state.active_screenshare.is_some(),
                                "RtcActor received StopScreenshare command"
                            );
                        }
                        if let crate::protocol::RtcCommand::SetMicMeterStreaming(enabled) = &cmd {
                            mic_meter_detail_active.store(*enabled, Ordering::Release);
                        }
                        let outcome = state.reduce_command(cmd);
                        if !emit_state_and_errors(&endpoints.evt_tx, &state, outcome.state_changed, &outcome.edge_events).await {
                            break;
                        }
                        let mut should_exit = false;
                        for effect in outcome.effects {
                            match effect {
                                RtcEffect::ShutdownActor => {
                                    mic_testing_active.store(false, Ordering::Release);
                                    audio_device.set_mic_testing_active(false);
                                    teardown_active_call(&mut active, &signalling, &shared_mixer, &endpoints.evt_tx, &mut telemetry_agg, true).await;
                                    telemetry_tick = None;
                                    soundboard_limiter.clear();
                                    stop_ptt(&mut ptt_session).await;
                                    should_exit = true;
                                }
                                RtcEffect::JoinRoomCall {
                                    room_id,
                                    voice_profile,
                                    voice_input_mode,
                                    force_takeover,
                                } => {
                                    mic_testing_active.store(false, Ordering::Release);
                                    audio_device.set_mic_testing_active(false);
                                    if active.is_some() {
                                        tracing::warn!(
                                            new_room_id = %room_id,
                                            "Tearing down lingering call runtime before JoinRoomCall"
                                        );
                                        teardown_active_call(&mut active, &signalling, &shared_mixer, &endpoints.evt_tx, &mut telemetry_agg, false).await;
                                        let _ = telemetry_tick.take();
                                    }
                                    telemetry_log_tick = 0;
                                    tracing::info!(
                                        room_id = %room_id,
                                        voice_profile = ?voice_profile,
                                        voice_input_mode = ?voice_input_mode,
                                        force_takeover,
                                        "LiveKit call join started"
                                    );
                                    *lock_unpoisoned(&voice_gate) = VoiceGate::new(voice_input_mode);
                                    soundboard_limiter.clear();
                                    match start_call(
                                        &room_id,
                                        voice_profile,
                                        force_takeover,
                                        &mut state,
                                        &mut active,
                                        &signalling,
                                        &jwt_exchanger,
                                        &transport,
                                        &audio_device,
                                        &endpoints.evt_tx,
                                        &voice_gate,
                                        &mute_deafen,
                                        &shared_mixer,
                                        &mut soundboard_limiter,
                                        override_mic_rx.take(),
                                        &mic_meter_detail_active,
                                        &mic_testing_active,
                                        #[cfg(feature = "audio-io")]
                                        soundboard_reverse_tap.as_ref(),
                                    ).await {
                                        Err(err) => {
                                            tracing::error!(room_id = %room_id, error = %err, "LiveKit call join failed");
                                            let out = state.reduce_internal_event(RtcInternalEvent::Error {
                                                scope: "join_call".to_owned(),
                                                message: err.to_string(),
                                                fatal: true,
                                            });
                                            let _ = emit_state_and_errors(&endpoints.evt_tx, &state, out.state_changed, &out.edge_events).await;
                                            teardown_active_call(&mut active, &signalling, &shared_mixer, &endpoints.evt_tx, &mut telemetry_agg, false).await;
                                            let _ = telemetry_tick.take();
                                        }
                                        Ok(StartCallOutcome::TakeoverConfirmationRequired {
                                            room_id,
                                            other_device_ids,
                                        }) => {
                                            let out = state.reduce_internal_event(
                                                RtcInternalEvent::CallTakeoverConfirmationRequired {
                                                    room_id,
                                                    other_device_ids,
                                                    message: CALL_ACTIVE_ON_OTHER_DEVICE_WARNING.to_owned(),
                                                },
                                            );
                                            let _ = emit_state_and_errors(
                                                &endpoints.evt_tx,
                                                &state,
                                                out.state_changed,
                                                &out.edge_events,
                                            )
                                            .await;
                                        }
                                        Ok(StartCallOutcome::YieldedDuringConnect {
                                            room_id,
                                            new_device_id,
                                        }) => {
                                            execute_call_takeover_yield(
                                                room_id,
                                                new_device_id,
                                                &mut state,
                                                &mut active,
                                                &signalling,
                                                &shared_mixer,
                                                &endpoints.evt_tx,
                                                &mut telemetry_agg,
                                                &mut telemetry_tick,
                                                &mut telemetry_log_tick,
                                                &mut soundboard_limiter,
                                                &mut ptt_session,
                                            )
                                            .await;
                                        }
                                        Ok(StartCallOutcome::Connected) => {
                                            tracing::info!(room_id = %room_id, "LiveKit call join completed");
                                            let mut tick = tokio::time::interval(Duration::from_secs(TELEMETRY_INTERVAL_SECS));
                                            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                                            telemetry_tick = Some(tick);
                                            sync_ptt_session(state.voice_input_mode, &options.ptt_backend, &options.ptt_shortcut, &mut ptt_session).await;
                                        }
                                    }
                                }
                                RtcEffect::LeaveRoomCall => {
                                    tracing::info!(
                                        room_id = ?active.as_ref().map(|r| r.room_id.as_str()),
                                        "LeaveRoomCall requested"
                                    );
                                    teardown_active_call(&mut active, &signalling, &shared_mixer, &endpoints.evt_tx, &mut telemetry_agg, false).await;
                                    telemetry_tick = None;
                                    telemetry_log_tick = 0;
                                    soundboard_limiter.clear();
                                    stop_ptt(&mut ptt_session).await;
                                    schedule_delayed_heap_trim(&mut delayed_heap_trim, DELAYED_HEAP_TRIM_DELAY, HeapTrimScope::IdleOrTray);
                                }
                                RtcEffect::ForceDisconnectCall { room_id, notice } => {
                                    tracing::info!(
                                        room_id = %room_id,
                                        notice = %notice,
                                        "ForceDisconnectCall triggered by room moderation"
                                    );
                                    teardown_active_call(&mut active, &signalling, &shared_mixer, &endpoints.evt_tx, &mut telemetry_agg, false).await;
                                    telemetry_tick = None;
                                    telemetry_log_tick = 0;
                                    soundboard_limiter.clear();
                                    stop_ptt(&mut ptt_session).await;
                                    let _ = endpoints
                                        .evt_tx
                                        .send_async(RtcEvent::CallNotice {
                                            room_id,
                                            message: notice,
                                        })
                                        .await;
                                    schedule_delayed_heap_trim(&mut delayed_heap_trim, DELAYED_HEAP_TRIM_DELAY, HeapTrimScope::IdleOrTray);
                                }
                                RtcEffect::ApplyLocalMuteDeafen {
                                    mic_muted,
                                    deafened,
                                    server_muted,
                                } => {
                                    let effective_mic_muted = mic_muted || deafened || server_muted;
                                    *lock_unpoisoned(&mute_deafen) =
                                        (mic_muted, deafened, server_muted);
                                    shared_mixer.set_deafened(deafened);
                                    if deafened || server_muted {
                                        lock_unpoisoned(&voice_gate).set_ptt_pressed(false, now_ms());
                                    }
                                    if let Some(rt) = active.as_mut() {
                                        // Deafen silences mic/PTT, remote Voice, and soundboard SFX,
                                        // while keeping the playback sink live for ScreenShareAudio.
                                        if let Some(pb) = rt.playback_session.as_ref() {
                                            pb.set_output_muted(false);
                                        }
                                        if let Some(session) = rt.session.as_mut() {
                                            if let Err(err) = session
                                                .set_microphone_muted(effective_mic_muted)
                                                .await
                                            {
                                                tracing::warn!(%err, "set_microphone_muted failed");
                                            }
                                        }
                                    }
                                }
                                RtcEffect::UpdateMicrophoneProcessing { profile } => {
                                    audio_device.set_aec_enabled(profile.params().echo_cancellation);
                                    if let Some(rt) = active.as_mut() {
                                        if state.connection == CallConnectionState::Reconnecting {
                                            rt.pending_mic_profile_republish = Some(profile);
                                        } else {
                                            rt.pending_mic_profile_republish = None;
                                            if let Err(err) = republish_mic_track(
                                                rt,
                                                profile,
                                                state.effective_mic_muted(),
                                            )
                                            .await
                                            {
                                                let _ = endpoints
                                                    .evt_tx
                                                    .send_async(RtcEvent::ErrorOccurred {
                                                        scope: "voice_profile".to_owned(),
                                                        message: err.to_string(),
                                                    })
                                                    .await;
                                            }
                                        }
                                    }
                                }
                                RtcEffect::UpdateVoiceInputMode { mode } => {
                                    lock_unpoisoned(&voice_gate).set_mode(mode);
                                    if active.is_some() {
                                        sync_ptt_session(mode, &options.ptt_backend, &options.ptt_shortcut, &mut ptt_session).await;
                                    }
                                }
                                RtcEffect::RebindAudioInputDevice { device } => {
                                    audio_device.set_input_device(device);
                                    if let Some(rt) = active.as_mut() {
                                        if let Some(t) = rt.mic_pump_task.take() {
                                            t.abort();
                                            let _ = tokio::time::timeout(TASK_JOIN_TIMEOUT, t).await;
                                        }
                                        if let Some(mut mic) = rt.mic_session.take() {
                                            mic.stop().await;
                                        }
                                        match audio_device.start_mic_capture(AudioChannels::Mono).await {
                                            Ok(mut new_mic) => {
                                                if let Some(new_rx) = new_mic.take_receiver() {
                                                    let publish_needed = lock_unpoisoned(&rt.mic_sfu_tx_slot).is_none();
                                                    if publish_needed {
                                                        if let Some(session) = rt.session.as_mut() {
                                                            match session.publish_microphone(state.voice_profile).await {
                                                                Ok(sfu_tx) => {
                                                                    let effective_muted =
                                                                        state.effective_mic_muted();
                                                                    *lock_unpoisoned(&mute_deafen) = (
                                                                        state.mic_muted,
                                                                        state.deafened,
                                                                        state.mic_force_muted_by_room,
                                                                    );
                                                                    if effective_muted {
                                                                        let _ = session.set_microphone_muted(true).await;
                                                                    }
                                                                    *lock_unpoisoned(&rt.mic_sfu_tx_slot) = Some(sfu_tx);
                                                                }
                                                                Err(err) => {
                                                                    tracing::warn!(
                                                                        %err,
                                                                        "Failed publishing microphone after listen-only rebind"
                                                                    );
                                                                }
                                                            }
                                                        }
                                                    }
                                                    rt.mic_session = Some(new_mic);
                                                    rt.mic_pump_task = Some(spawn_mic_gate_pump(
                                                        new_rx,
                                                        Arc::clone(&rt.mic_sfu_tx_slot),
                                                        Arc::clone(&voice_gate),
                                                        Arc::clone(&mute_deafen),
                                                        endpoints.evt_tx.clone(),
                                                        audio_device.reports_device_loss(),
                                                        Arc::clone(&mic_meter_detail_active),
                                                        Arc::clone(&mic_testing_active),
                                                        Arc::clone(&rt.mic_loopback_tx_slot),
                                                    ));
                                                    let warn_out = state.reduce_internal_event(
                                                        RtcInternalEvent::MicUnavailableChanged {
                                                            warning: None,
                                                        },
                                                    );
                                                    let _ = emit_state_and_errors(
                                                        &endpoints.evt_tx,
                                                        &state,
                                                        warn_out.state_changed,
                                                        &warn_out.edge_events,
                                                    )
                                                    .await;
                                                } else {
                                                    new_mic.stop().await;
                                                    let friendly = crate::voice::classify_audio_device_error(
                                                        "mic session missing receiver",
                                                        true,
                                                    );
                                                    let warn_out = state.reduce_internal_event(
                                                        RtcInternalEvent::MicUnavailableChanged {
                                                            warning: Some(friendly),
                                                        },
                                                    );
                                                    let _ = emit_state_and_errors(
                                                        &endpoints.evt_tx,
                                                        &state,
                                                        warn_out.state_changed,
                                                        &warn_out.edge_events,
                                                    )
                                                    .await;
                                                }
                                            }
                                            Err(err) => {
                                                let friendly = crate::voice::classify_audio_device_error(
                                                    &err.to_string(),
                                                    true,
                                                );
                                                let warn_out = state.reduce_internal_event(
                                                    RtcInternalEvent::MicUnavailableChanged {
                                                        warning: Some(friendly),
                                                    },
                                                );
                                                let _ = emit_state_and_errors(
                                                    &endpoints.evt_tx,
                                                    &state,
                                                    warn_out.state_changed,
                                                    &warn_out.edge_events,
                                                )
                                                .await;
                                            }
                                        }
                                    }
                                }
                                RtcEffect::RebindAudioOutputDevice { device } => {
                                    audio_device.set_output_device(device);
                                    if let Some(rt) = active.as_mut() {
                                        if rt.mic_loopback_session.is_some() {
                                            *lock_unpoisoned(&rt.mic_loopback_tx_slot) = None;
                                            if let Some(mut lb) = rt.mic_loopback_session.take() {
                                                lb.stop().await;
                                            }
                                            if let Ok(new_lb) =
                                                audio_device.start_playback_output_unregistered().await
                                            {
                                                new_lb.set_output_muted(false);
                                                *lock_unpoisoned(&rt.mic_loopback_tx_slot) = Some(new_lb.frames.clone());
                                                rt.mic_loopback_session = Some(new_lb);
                                            }
                                        }
                                        *lock_unpoisoned(&rt.playback_tx_slot) = None;
                                        if let Some(mut pb) = rt.playback_session.take() {
                                            pb.stop().await;
                                        }
                                        match audio_device.start_playback_output().await {
                                            Ok(new_pb) => {
                                                // Keep playback sink live even when deafened so ScreenShareAudio plays.
                                                new_pb.set_output_muted(false);
                                                *lock_unpoisoned(&rt.playback_tx_slot) =
                                                    Some(new_pb.frames.clone());
                                                rt.playback_session = Some(new_pb);
                                            }
                                            Err(err) => {
                                                let friendly = crate::voice::classify_audio_device_error(
                                                    &err.to_string(),
                                                    false,
                                                );
                                                let _ = endpoints
                                                    .evt_tx
                                                    .send_async(RtcEvent::ErrorOccurred {
                                                        scope: "audio_output".to_owned(),
                                                        message: friendly,
                                                    })
                                                    .await;
                                            }
                                        }
                                    }
                                }
                                RtcEffect::SetPttGate { pressed } => {
                                    let effective = pressed && !state.deafened;
                                    lock_unpoisoned(&voice_gate).set_ptt_pressed(effective, now_ms());
                                }
                                RtcEffect::StartOrUpdateScreenshare { plan, .. } => {
                                    if let Some(rt) = active.as_mut() {
                                        match start_or_restart_screenshare(
                                            rt,
                                            &plan,
                                            &signalling,
                                            &options.screenshare_provider,
                                            &local_preview_enabled,
                                            &screenshare_ended_tx,
                                            &screenshare_audio_ended_tx,
                                            &endpoints.evt_tx,
                                            &mut telemetry_agg,
                                        ).await {
                                            Ok(start_out) => {
                                                let mut any_changed = false;
                                                if start_out.effective_plan != *plan {
                                                    let plan_out = state.reduce_internal_event(
                                                        RtcInternalEvent::ScreensharePlanResolved {
                                                            plan: start_out.effective_plan,
                                                        },
                                                    );
                                                    any_changed |= plan_out.state_changed;
                                                }
                                                let out = state.reduce_internal_event(
                                                    RtcInternalEvent::LocalScreenshareAudioState {
                                                        active: start_out.audio_active,
                                                    },
                                                );
                                                let _ = emit_state_and_errors(
                                                    &endpoints.evt_tx,
                                                    &state,
                                                    any_changed || out.state_changed,
                                                    &out.edge_events,
                                                )
                                                .await;
                                                if let Some(warn_msg) = start_out.audio_warning {
                                                    let scope = if start_out.audio_active {
                                                        SCREENSHARE_AUDIO_DEGRADED_SCOPE
                                                    } else {
                                                        SCREENSHARE_AUDIO_ERROR_SCOPE
                                                    };
                                                    let _ = endpoints
                                                        .evt_tx
                                                        .send_async(RtcEvent::ErrorOccurred {
                                                            scope: scope.to_owned(),
                                                            message: warn_msg,
                                                        })
                                                        .await;
                                                }
                                            }
                                            Err(err) => {
                                                let out = state.reduce_internal_event(RtcInternalEvent::ScreenshareFailed {
                                                    message: err.to_string(),
                                                });
                                                let _ = emit_state_and_errors(&endpoints.evt_tx, &state, out.state_changed, &out.edge_events).await;
                                                let _ = endpoints.evt_tx.send_async(RtcEvent::TelemetryTick(state.telemetry.clone())).await;
                                            }
                                        }
                                    }
                                }
                                RtcEffect::UpdateScreenshareVideoParams { resolution, fps } => {
                                    if let Some(rt) = active.as_ref() {
                                        if let Some(stopper) = rt.screenshare_stopper.as_ref() {
                                            stopper.update_dual_share_video_params(resolution, fps);
                                        }
                                        if let Some(session) = rt.session.as_ref() {
                                            session.update_screenshare_video_params(resolution, fps);
                                            tracing::info!(
                                                room_id = %rt.room_id,
                                                resolution = resolution.label(),
                                                fps = fps.as_u32(),
                                                "Updated live screenshare target resolution/FPS without restarting capture or track"
                                            );
                                        }
                                    }
                                }
                                RtcEffect::StopScreenshare => {
                                    if let Some(rt) = active.as_mut() {
                                        stop_screenshare_streams(rt, &endpoints.evt_tx, &mut telemetry_agg, true, "stop_screenshare").await;
                                        let _ = endpoints.evt_tx.send_async(RtcEvent::TelemetryTick(state.telemetry.clone())).await;
                                        schedule_delayed_heap_trim(&mut delayed_heap_trim, DELAYED_HEAP_TRIM_DELAY, HeapTrimScope::ActiveCall);
                                    }
                                }
                                RtcEffect::SetScreenshareAudioEnabled { enabled } => {
                                    if let Some(rt) = active.as_mut() {
                                        if enabled {
                                            match enable_screenshare_audio(
                                                rt,
                                                &options.screenshare_provider,
                                                &screenshare_audio_ended_tx,
                                            )
                                            .await
                                            {
                                                Ok(startup_warning) => {
                                                    let out = state.reduce_internal_event(
                                                        RtcInternalEvent::LocalScreenshareAudioState {
                                                            active: true,
                                                        },
                                                    );
                                                    let _ = emit_state_and_errors(
                                                        &endpoints.evt_tx,
                                                        &state,
                                                        out.state_changed,
                                                        &out.edge_events,
                                                    )
                                                    .await;
                                                    if let Some(warn_msg) = startup_warning {
                                                        let _ = endpoints
                                                            .evt_tx
                                                            .send_async(RtcEvent::ErrorOccurred {
                                                                scope: SCREENSHARE_AUDIO_DEGRADED_SCOPE
                                                                    .to_owned(),
                                                                message: warn_msg,
                                                            })
                                                            .await;
                                                    }
                                                }
                                                Err(err) => {
                                                    tracing::warn!(
                                                        event = "screenshare_audio_unavailable",
                                                        %err,
                                                        "Failed enabling screenshare system audio mid-share; keeping video screenshare active"
                                                    );
                                                    let out = state.reduce_internal_event(
                                                        RtcInternalEvent::LocalScreenshareAudioState {
                                                            active: false,
                                                        },
                                                    );
                                                    let _ = emit_state_and_errors(
                                                        &endpoints.evt_tx,
                                                        &state,
                                                        out.state_changed,
                                                        &out.edge_events,
                                                    )
                                                    .await;
                                                    let _ = endpoints
                                                        .evt_tx
                                                        .send_async(RtcEvent::ErrorOccurred {
                                                            scope: "screenshare_audio".to_owned(),
                                                            message: err.to_string(),
                                                        })
                                                        .await;
                                                }
                                            }
                                        } else {
                                            stop_screenshare_audio_only(rt, "toggle_off").await;
                                        }
                                    }
                                }
                                RtcEffect::UpdateScreenshareAudioFilter(filter) => {
                                    if let Some(rt) = active.as_ref() {
                                        if let Some(stopper) = rt.screenshare_audio_stopper.as_ref()
                                        {
                                            stopper.update_audio_filter(&filter);
                                            tracing::info!(
                                                room_id = %rt.room_id,
                                                mode = ?filter.mode,
                                                app_count = filter.app_ids.len(),
                                                "Updated live screenshare audio filter in place without restarting video"
                                            );
                                        }
                                    }
                                }
                                RtcEffect::UpdateDualShareCompositor {
                                    layout,
                                    focus_mode,
                                    swapped,
                                } => {
                                    if let Some(rt) = active.as_ref() {
                                        if let Some(stopper) = rt.screenshare_stopper.as_ref() {
                                            stopper.update_dual_share_state(
                                                layout,
                                                focus_mode,
                                                swapped,
                                            );
                                            tracing::info!(
                                                room_id = %rt.room_id,
                                                ?layout,
                                                ?focus_mode,
                                                swapped,
                                                "Updated live Dual-App compositor layout without restarting capture or track"
                                            );
                                        }
                                    }
                                }
                                RtcEffect::ReplaceDualShareSlot {
                                    slot,
                                    target_id,
                                    label,
                                } => {
                                    if let Some(rt) = active.as_ref() {
                                        let active_fps = state
                                            .active_screenshare
                                            .as_ref()
                                            .map(|p| p.config.fps.as_u32())
                                            .unwrap_or(30);
                                        if let Some(stopper) = rt.screenshare_stopper.as_ref() {
                                            match stopper
                                                .replace_dual_share_slot(
                                                    slot,
                                                    target_id.clone(),
                                                    active_fps,
                                                )
                                                .await
                                            {
                                                Ok(resolved_label) => {
                                                    let out = state.reduce_internal_event(
                                                        RtcInternalEvent::DualShareSlotReplaced {
                                                            slot,
                                                            target_id,
                                                            label: resolved_label.or(label),
                                                        },
                                                    );
                                                    let _ = emit_state_and_errors(
                                                        &endpoints.evt_tx,
                                                        &state,
                                                        out.state_changed,
                                                        &out.edge_events,
                                                    )
                                                    .await;
                                                }
                                                Err(err) => {
                                                    let msg = err.to_string();
                                                    if !msg.to_ascii_lowercase().contains("cancel") {
                                                        tracing::warn!(
                                                            ?slot,
                                                            %err,
                                                            "Failed replacing Dual-App capture slot; keeping existing stream live"
                                                        );
                                                        let _ = endpoints
                                                            .evt_tx
                                                            .send_async(RtcEvent::ErrorOccurred {
                                                                scope: "dual_screenshare".to_owned(),
                                                                message: msg,
                                                            })
                                                            .await;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                                RtcEffect::SetLocalScreensharePreviewEnabled(enabled) => {
                                    local_preview_enabled.store(enabled, Ordering::Release);
                                }
                                RtcEffect::SetTrayVideoPaused(paused) => {
                                    tray_video_paused = paused;
                                    if let Some(rt) = active.as_mut() {
                                        if paused {
                                            pause_remote_video_for_tray(rt).await;
                                            schedule_delayed_heap_trim(&mut delayed_heap_trim, DELAYED_HEAP_TRIM_DELAY, HeapTrimScope::ActiveCall);
                                        } else {
                                            resume_remote_video_from_tray(rt).await;
                                        }
                                    }
                                }
                                RtcEffect::TrimForTray => {
                                    if active.is_none() {
                                        let _ = tokio::task::spawn_blocking(trim_idle_process_memory).await;
                                    } else {
                                        let _ = tokio::task::spawn_blocking(trim_allocator_after_call).await;
                                    }
                                    schedule_delayed_heap_trim(&mut delayed_heap_trim, TRAY_FOLLOWUP_HEAP_TRIM_DELAY, HeapTrimScope::IdleOrTray);
                                }
                                RtcEffect::SetRemoteScreenshareWatching {
                                    participant_id,
                                    video_track_id,
                                    subscribed,
                                } => {
                                    if let Some(rt) = active.as_mut() {
                                        let mut video_sids: BTreeSet<String> = rt
                                            .published_remote_video_tracks
                                            .get(&participant_id)
                                            .cloned()
                                            .unwrap_or_default();
                                        if !video_track_id.trim().is_empty() {
                                            video_sids.insert(video_track_id);
                                        }
                                        let audio_sids: BTreeSet<String> = rt
                                            .published_remote_screenshare_audio_tracks
                                            .get(&participant_id)
                                            .cloned()
                                            .unwrap_or_default();

                                        if subscribed {
                                            rt.unsubscribed_remote_video_tracks
                                                .retain(|(pid, _)| pid != &participant_id);
                                            rt.unsubscribed_remote_screenshare_audio_tracks
                                                .retain(|(pid, _)| pid != &participant_id);
                                            for tid in &video_sids {
                                                rt.requested_watch_video_tracks
                                                    .insert((participant_id.clone(), tid.clone()));
                                            }
                                            for tid in &audio_sids {
                                                rt.requested_watch_audio_tracks
                                                    .insert((participant_id.clone(), tid.clone()));
                                            }
                                        } else {
                                            rt.requested_watch_video_tracks
                                                .retain(|(pid, _)| pid != &participant_id);
                                            rt.tray_paused_video_tracks
                                                .retain(|(pid, _)| pid != &participant_id);
                                            rt.requested_watch_audio_tracks
                                                .retain(|(pid, _)| pid != &participant_id);
                                            for tid in &video_sids {
                                                rt.unsubscribed_remote_video_tracks
                                                    .insert((participant_id.clone(), tid.clone()));
                                            }
                                            for tid in &audio_sids {
                                                rt.unsubscribed_remote_screenshare_audio_tracks
                                                    .insert((participant_id.clone(), tid.clone()));
                                            }
                                        }

                                        if let Some(session) = rt.session.as_ref() {
                                            for tid in video_sids.iter().chain(audio_sids.iter()) {
                                                if let Err(err) = session
                                                    .set_remote_track_subscribed(
                                                        &participant_id,
                                                        tid,
                                                        subscribed,
                                                    )
                                                    .await
                                                {
                                                    tracing::warn!(
                                                        participant_id = %participant_id,
                                                        track_id = %tid,
                                                        subscribed,
                                                        %err,
                                                        "Failed updating remote screenshare track subscription"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                RtcEffect::UpdateRemoteVideoViewport {
                                    participant_id,
                                    track_id,
                                    visible,
                                    width,
                                    height,
                                } => {
                                    if let Some(rt) = active.as_ref() {
                                        if let Some(session) = rt.session.as_ref() {
                                            if let Err(err) = session
                                                .update_remote_video_viewport(
                                                    &participant_id,
                                                    &track_id,
                                                    visible,
                                                    width,
                                                    height,
                                                )
                                                .await
                                            {
                                                tracing::warn!(
                                                    participant_id = %participant_id,
                                                    track_id = %track_id,
                                                    visible,
                                                    width,
                                                    height,
                                                    %err,
                                                    "Failed updating remote video viewport state"
                                                );
                                            }
                                        }
                                    }
                                }
                                RtcEffect::ApplyMicTestingState { active: test_active, loopback } => {
                                    mic_testing_active.store(test_active, Ordering::Release);
                                    audio_device.set_mic_testing_active(test_active);
                                    if let Some(rt) = active.as_mut() {
                                        if test_active && loopback {
                                            if rt.mic_loopback_session.is_none() {
                                                match audio_device
                                                    .start_playback_output_unregistered()
                                                    .await
                                                {
                                                    Ok(lb) => {
                                                        // Keep loopback audibly unmuted even if call deafen is on;
                                                        // runs inside Ratrix's own process so SystemLoopback excludes it.
                                                        lb.set_output_muted(false);
                                                        *lock_unpoisoned(&rt.mic_loopback_tx_slot) = Some(lb.frames.clone());
                                                        rt.mic_loopback_session = Some(lb);
                                                    }
                                                    Err(err) => {
                                                        let _ = endpoints
                                                            .evt_tx
                                                            .send_async(RtcEvent::ErrorOccurred {
                                                                scope: "mic_test".to_owned(),
                                                                message: format!("Failed opening mic test playback: {err}"),
                                                            })
                                                            .await;
                                                    }
                                                }
                                            }
                                        } else {
                                            *lock_unpoisoned(&rt.mic_loopback_tx_slot) = None;
                                            if let Some(mut lb) = rt.mic_loopback_session.take() {
                                                lb.stop().await;
                                            }
                                        }
                                        if rt.last_published_testing_mic != test_active {
                                            rt.last_published_testing_mic = test_active;
                                            if let Some(session) = rt.session.as_ref() {
                                                let payload = encode_mic_test_signal(test_active);
                                                if let Err(err) = session
                                                    .send_ephemeral_data(
                                                        MIC_TEST_DATA_TOPIC.to_owned(),
                                                        payload,
                                                    )
                                                    .await
                                                {
                                                    tracing::debug!(
                                                        %err,
                                                        testing_mic = test_active,
                                                        "Non-fatal failure publishing ephemeral testing_mic state"
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                                RtcEffect::SyncPlaybackMixerState => {
                                    sync_mixer_gains(&state, &shared_mixer);
                                }
                                RtcEffect::PublishSoundboardPlay { payload } => {
                                    if let Some(rt) = active.as_ref() {
                                        if let Some(session) = rt.session.as_ref() {
                                            if !session.is_data_encryption_enabled() {
                                                let _ = endpoints
                                                    .evt_tx
                                                    .send_async(RtcEvent::ErrorOccurred {
                                                        scope: "soundboard".to_owned(),
                                                        message: "refusing to send m.soundboard.play while LiveKit data encryption is disabled".to_owned(),
                                                    })
                                                    .await;
                                            } else if !soundboard_limiter
                                                .allow(&rt.local_user_id, now_ms())
                                            {
                                                let _ = endpoints
                                                    .evt_tx
                                                    .send_async(RtcEvent::SoundboardPacketRejected {
                                                        sender_participant_id: Some(
                                                            rt.local_sfu_identity.clone(),
                                                        ),
                                                        reason: SoundboardRejectReason::RateLimited
                                                            .as_code()
                                                            .to_owned(),
                                                    })
                                                    .await;
                                            } else {
                                                match payload.to_json_bytes() {
                                                    Ok(bytes) => {
                                                        if let Err(err) = session
                                                            .send_encrypted_data(
                                                                SOUNDBOARD_DATA_TOPIC.to_owned(),
                                                                bytes,
                                                            )
                                                            .await
                                                        {
                                                            let _ = endpoints
                                                                .evt_tx
                                                                .send_async(
                                                                    RtcEvent::ErrorOccurred {
                                                                        scope: "soundboard"
                                                                            .to_owned(),
                                                                        message: err.to_string(),
                                                                    },
                                                                )
                                                                .await;
                                                        } else {
                                                            let _ = endpoints
                                                                .evt_tx
                                                                .send_async(
                                                                    RtcEvent::SoundboardPlayReceived {
                                                                        sender_participant_id: rt
                                                                            .local_sfu_identity
                                                                            .clone(),
                                                                        sender_user_id: rt
                                                                            .local_user_id
                                                                            .clone(),
                                                                        url: payload.url,
                                                                        shortcode: payload
                                                                            .shortcode,
                                                                        is_local: true,
                                                                    },
                                                                )
                                                                .await;
                                                        }
                                                    }
                                                    Err(err) => {
                                                        let _ = endpoints
                                                            .evt_tx
                                                            .send_async(RtcEvent::ErrorOccurred {
                                                                scope: "soundboard".to_owned(),
                                                                message: err.to_string(),
                                                            })
                                                            .await;
                                                    }
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        if should_exit {
                            break;
                        }
                    }
                    Err(_) => {
                        teardown_active_call(&mut active, &signalling, &shared_mixer, &endpoints.evt_tx, &mut telemetry_agg, true).await;
                        stop_ptt(&mut ptt_session).await;
                        break;
                    }
                }
            }
            ended_res = screenshare_ended_rx.recv_async() => {
                if let Ok(ended_gen) = ended_res {
                    if let Some(rt) = active.as_mut() {
                        if rt.screenshare_generation == ended_gen && state.active_screenshare.is_some() {
                            tracing::info!(
                                generation = ended_gen,
                                "Screenshare capture ended externally (e.g. compositor/portal stop); triggering StopScreenshare teardown"
                            );
                            let out = state.reduce_command(crate::protocol::RtcCommand::StopScreenshare);
                            let _ = emit_state_and_errors(&endpoints.evt_tx, &state, out.state_changed, &out.edge_events).await;
                            stop_screenshare_streams(rt, &endpoints.evt_tx, &mut telemetry_agg, true, "external_stop").await;
                            let _ = endpoints.evt_tx.send_async(RtcEvent::TelemetryTick(state.telemetry.clone())).await;
                            schedule_delayed_heap_trim(&mut delayed_heap_trim, DELAYED_HEAP_TRIM_DELAY, HeapTrimScope::ActiveCall);
                        }
                    }
                }
            }
            dual_status_res = recv_opt_flume(active.as_ref().and_then(|rt| rt.dual_slot_status_rx.as_ref())) => {
                if let Some((slot_a, slot_b)) = dual_status_res {
                    let out = state.reduce_internal_event(
                        RtcInternalEvent::DualShareSlotStatusUpdated { slot_a, slot_b },
                    );
                    let _ = emit_state_and_errors(
                        &endpoints.evt_tx,
                        &state,
                        out.state_changed,
                        &out.edge_events,
                    )
                    .await;
                }
            }
            audio_ended_res = screenshare_audio_ended_rx.recv_async() => {
                if let Ok((ended_gen, maybe_err)) = audio_ended_res {
                    if let Some(rt) = active.as_mut() {
                        if rt.screenshare_generation == ended_gen {
                            end_local_screenshare_audio_unexpectedly(
                                rt,
                                &mut state,
                                &endpoints.evt_tx,
                                "System audio capture",
                                maybe_err,
                            )
                            .await;
                        }
                    }
                }
            }
            sig_res = recv_opt_flume(active.as_ref().and_then(|rt| rt.signalling_sub.as_ref().map(|s| &s.events))) => {
                if let Some(sig_ev) = sig_res {
                    if let Some((yield_room_id, new_device_id)) =
                        handle_signalling_event(sig_ev, &mut state, &mut active, &signalling, &endpoints.evt_tx).await
                    {
                        execute_call_takeover_yield(
                            yield_room_id,
                            new_device_id,
                            &mut state,
                            &mut active,
                            &signalling,
                            &shared_mixer,
                            &endpoints.evt_tx,
                            &mut telemetry_agg,
                            &mut telemetry_tick,
                            &mut telemetry_log_tick,
                            &mut soundboard_limiter,
                            &mut ptt_session,
                        )
                        .await;
                        schedule_delayed_heap_trim(&mut delayed_heap_trim, DELAYED_HEAP_TRIM_DELAY, HeapTrimScope::IdleOrTray);
                    }
                }
            }
            tr_res = recv_opt_flume(active.as_ref().and_then(|rt| rt.transport_rx.as_ref())) => {
                if let Some(tr_ev) = tr_res {
                    let needs_delayed_trim = matches!(
                        &tr_ev,
                        TransportEvent::RemoteVideoTrackUnsubscribed { .. }
                            | TransportEvent::RemoteVideoTrackUnpublished { .. }
                    );
                    let disconnected = handle_transport_event(tr_ev, &mut state, &mut active, &signalling, &shared_mixer, &mut soundboard_limiter, &endpoints.evt_tx, tray_video_paused).await;
                    if disconnected {
                        teardown_active_call(&mut active, &signalling, &shared_mixer, &endpoints.evt_tx, &mut telemetry_agg, false).await;
                        telemetry_tick = None;
                        soundboard_limiter.clear();
                        stop_ptt(&mut ptt_session).await;
                        schedule_delayed_heap_trim(&mut delayed_heap_trim, DELAYED_HEAP_TRIM_DELAY, HeapTrimScope::IdleOrTray);
                    } else if needs_delayed_trim {
                        schedule_delayed_heap_trim(&mut delayed_heap_trim, DELAYED_HEAP_TRIM_DELAY, HeapTrimScope::ActiveCall);
                    }
                }
            }
            ptt_res = recv_opt_flume(ptt_session.as_ref().map(|p| p.events())) => {
                if let Some(ptt_ev) = ptt_res {
                    let pressed_opt = match ptt_ev {
                        PttEvent::Pressed { .. } => Some(true),
                        PttEvent::Released { .. } => Some(false),
                        PttEvent::BindingChanged { .. } => None,
                    };
                    if let Some(pressed) = pressed_opt {
                        let effective =
                            pressed && !state.deafened && !state.mic_force_muted_by_room;
                        lock_unpoisoned(&voice_gate).set_ptt_pressed(effective, now_ms());
                        let out = state.reduce_internal_event(RtcInternalEvent::PttStateChanged(effective));
                        let _ = emit_state_and_errors(&endpoints.evt_tx, &state, out.state_changed, &out.edge_events).await;
                    }
                }
            }
            _ = async {
                if let Some((sleep, _)) = delayed_heap_trim.as_mut() {
                    sleep.as_mut().await;
                }
            }, if delayed_heap_trim.is_some() => {
                let scope = delayed_heap_trim.take().map(|(_, s)| s).unwrap_or(HeapTrimScope::ActiveCall);
                if scope == HeapTrimScope::IdleOrTray && active.is_none() {
                    let _ = tokio::task::spawn_blocking(trim_idle_process_memory).await;
                } else {
                    let _ = tokio::task::spawn_blocking(trim_allocator_after_call).await;
                }
            }
            _ = next_opt_interval(&mut telemetry_tick) => {
                if let Some(rt) = active.as_mut() {
                    prune_stale_e2ee_track_errors(rt, &state);
                    if let Some(session) = rt.session.as_ref() {
                        let any_remote_video_subscribed = state
                            .participants
                            .values()
                            .any(|p| p.has_screenshare_video && p.screenshare_video_subscribed);
                        session.set_inbound_video_stats_enabled(any_remote_video_subscribed);
                        if let Ok(mut raw) = session.collect_stats().await {
                            let any_video_active = state.active_screenshare.is_some()
                                || state
                                    .participants
                                    .values()
                                    .any(|p| p.has_screenshare_video && p.screenshare_video_subscribed);
                            if !any_video_active {
                                raw.video_bytes_total = 0;
                                raw.video_frames_total = 0;
                                raw.active_video_codec = None;
                                raw.active_resolution = None;
                                raw.reported_fps = None;
                                raw.encoder_implementation = None;
                                raw.decoder_implementation = None;
                                raw.inbound_video_resolution = None;
                                raw.inbound_video_codec = None;
                                raw.freeze_count_total = 0;
                                raw.total_freeze_duration_ms_total = 0;
                                raw.bandwidth_limited = false;
                            }
                            let e2ee_status = compute_e2ee_status(rt, session.as_ref(), &state);
                            let backend = state.active_screenshare.as_ref().map(|s| s.selected_encoder.backend);
                            let snap = telemetry_agg.update(raw, backend, e2ee_status);
                            telemetry_log_tick = telemetry_log_tick.wrapping_add(1);
                            if telemetry_log_tick == 1 || telemetry_log_tick.is_multiple_of(5) {
                                tracing::debug!(
                                    room_id = %rt.room_id,
                                    rtt_ms = ?snap.rtt_ms,
                                    packet_loss_pct = snap.packet_loss_pct,
                                    video_bitrate_kbps = snap.video_bitrate_kbps,
                                    audio_bitrate_kbps = snap.audio_bitrate_kbps,
                                    fps = snap.fps,
                                    e2ee = snap.e2ee_status.tag(),
                                    encoder = ?snap.encoder_implementation,
                                    "RTC periodic telemetry"
                                );
                            }
                            let _ = state.reduce_internal_event(RtcInternalEvent::TelemetryUpdated(snap.clone()));
                            let _ = endpoints.evt_tx.send_async(RtcEvent::TelemetryTick(snap)).await;
                        }
                    }
                    if rt.room_encrypted {
                        let _ = maybe_run_e2ee_recovery_tick(
                            rt,
                            &mut state,
                            &signalling,
                            &endpoints.evt_tx,
                            Instant::now(),
                            now_ms(),
                        )
                        .await;
                        let has_pending = !rt.key_ring.peers_needing_local_key().is_empty();
                        if tick_local_key_retry(&mut local_key_retry_counter, has_pending) {
                            tracing::debug!(
                                room_id = %rt.room_id,
                                "Retrying pending local RTC E2EE key delivery"
                            );
                            send_pending_local_keys(&rt.room_id, &mut rt.key_ring, &signalling)
                                .await;
                        }
                    } else {
                        local_key_retry_counter = 0;
                    }
                } else {
                    local_key_retry_counter = 0;
                }
            }
        }
    }
}

enum StartCallOutcome {
    Connected,
    TakeoverConfirmationRequired {
        room_id: String,
        other_device_ids: Vec<String>,
    },
    YieldedDuringConnect {
        room_id: String,
        new_device_id: String,
    },
}

fn anchor_local_joined_ts_and_check_takeover(
    rt: &mut ActiveCallRuntime,
    members: &[CallMemberRecord],
    now: u64,
) -> Option<String> {
    if !rt.own_server_ts_anchored {
        if let Some(own) = members.iter().find(|m| {
            !m.is_expired(now)
                && m.user_id == rt.local_user_id
                && m.device_id == rt.local_device_id
                && m.created_ts_ms > 0
                && Some(m.created_ts_ms) != rt.initial_own_ts_ms
        }) {
            rt.local_joined_ts_ms = own.created_ts_ms.max(rt.min_takeover_baseline_ts_ms);
            rt.own_server_ts_anchored = true;
        }
    }
    detect_same_user_call_takeover(
        members,
        &rt.local_user_id,
        &rt.local_device_id,
        rt.local_joined_ts_ms,
        now,
    )
    .map(|m| m.device_id.clone())
}

#[allow(clippy::too_many_arguments)]
async fn execute_call_takeover_yield<S: MatrixRtcSignalling>(
    room_id: String,
    new_device_id: String,
    state: &mut RtcState,
    active: &mut Option<ActiveCallRuntime>,
    signalling: &Arc<S>,
    shared_mixer: &Arc<SharedMixerGains>,
    evt_tx: &flume::Sender<RtcEvent>,
    telemetry_agg: &mut TelemetryAggregator,
    telemetry_tick: &mut Option<tokio::time::Interval>,
    telemetry_log_tick: &mut u64,
    soundboard_limiter: &mut SoundboardRateLimiter,
    ptt_session: &mut Option<GlobalPttSession>,
) {
    tracing::info!(
        event = "call_takeover_yield",
        room_id = %room_id,
        new_device_id = %new_device_id,
        "call_takeover_yield: Call moved to another device"
    );
    teardown_active_call(
        active,
        signalling,
        shared_mixer,
        evt_tx,
        telemetry_agg,
        false,
    )
    .await;
    *telemetry_tick = None;
    *telemetry_log_tick = 0;
    soundboard_limiter.clear();
    stop_ptt(ptt_session).await;

    let out = state.reduce_internal_event(RtcInternalEvent::CallYieldedToOtherDevice {
        room_id: room_id.clone(),
        new_device_id,
        message: CALL_MOVED_TO_OTHER_DEVICE_NOTICE.to_owned(),
    });
    let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
    let _ = evt_tx
        .send_async(RtcEvent::CallNotice {
            room_id,
            message: CALL_MOVED_TO_OTHER_DEVICE_NOTICE.to_owned(),
        })
        .await;
}

#[allow(clippy::too_many_arguments)]
async fn start_call<S, J, T, A>(
    room_id: &str,
    voice_profile: VoiceProfile,
    force_takeover: bool,
    state: &mut RtcState,
    active: &mut Option<ActiveCallRuntime>,
    signalling: &Arc<S>,
    jwt_exchanger: &Arc<J>,
    transport: &Arc<T>,
    audio_device: &Arc<A>,
    evt_tx: &flume::Sender<RtcEvent>,
    voice_gate: &Arc<StdMutex<VoiceGate>>,
    mute_deafen: &Arc<StdMutex<(bool, bool, bool)>>,
    shared_mixer: &Arc<SharedMixerGains>,
    soundboard_limiter: &mut SoundboardRateLimiter,
    override_mic_rx: Option<FrameReceiver<RawAudioFrame>>,
    mic_meter_detail_active: &Arc<AtomicBool>,
    mic_testing_active: &Arc<AtomicBool>,
    #[cfg(feature = "audio-io")] soundboard_reverse_tap: Option<
        &crate::soundboard_output::SoundboardReverseTap,
    >,
) -> Result<StartCallOutcome, RtcError>
where
    S: MatrixRtcSignalling,
    J: SfuJwtExchanger,
    T: RtcTransport,
    A: LocalAudioDevice,
{
    let (local_user_id, local_device_id) = signalling.local_identity().await?;
    // Fail-closed: if room encryption state cannot be queried, keep E2EE strictly enabled.
    let room_encrypted = match signalling.is_room_encrypted(room_id).await {
        Ok(encrypted) => encrypted,
        Err(err) => {
            tracing::warn!(
                room_id = %room_id,
                %err,
                "Failed querying Matrix room encryption state; defaulting to call E2EE enabled"
            );
            true
        }
    };
    tracing::info!(
        room_id = %room_id,
        room_encrypted,
        "Determined Matrix room encryption policy for LiveKit call"
    );
    let discovery_res = signalling.discover_livekit_foci().await;
    let initial_members = signalling.fetch_room_members(room_id).await?;
    let ts_ms = now_ms();
    let other_own_devices =
        find_active_other_own_devices(&initial_members, &local_user_id, &local_device_id, ts_ms);
    if !force_takeover && !other_own_devices.is_empty() {
        let other_device_ids: Vec<String> = other_own_devices
            .iter()
            .map(|m| m.device_id.clone())
            .collect();
        tracing::info!(
            event = "call_join_blocked_other_device",
            room_id = %room_id,
            ?other_device_ids,
            "Blocked silent call join because account is already active on another device"
        );
        return Ok(StartCallOutcome::TakeoverConfirmationRequired {
            room_id: room_id.to_owned(),
            other_device_ids,
        });
    }

    let initial_own_ts_ms = initial_members
        .iter()
        .find(|m| {
            !m.is_expired(ts_ms)
                && m.user_id == local_user_id
                && m.device_id == local_device_id
                && m.created_ts_ms > 0
        })
        .map(|m| m.created_ts_ms);
    let max_preexisting_other_own_ts = other_own_devices
        .iter()
        .map(|m| m.created_ts_ms)
        .max()
        .unwrap_or(0);
    let publish_ts_ms = if max_preexisting_other_own_ts > 0 {
        ts_ms.max(max_preexisting_other_own_ts.saturating_add(1))
    } else {
        ts_ms
    };

    let discovered = match discovery_res {
        Ok(foci) => foci,
        Err(err) => {
            tracing::debug!(
                ?err,
                room_id,
                "Homeserver focus discovery yielded no focus; falling back to room call.member state"
            );
            Vec::new()
        }
    };

    let focus = elect_active_focus(&initial_members, &discovered, room_id, publish_ts_ms)
        .ok_or_else(|| {
            RtcError::Signalling("homeserver advertised no MSC4143 LiveKit RTC focus".to_owned())
        })?;

    let out = state.reduce_internal_event(RtcInternalEvent::FocusDiscovered {
        room_id: room_id.to_owned(),
        focus: focus.clone(),
    });
    let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;

    // Subscribe BEFORE publishing membership so fast peer responses aren't missed.
    let signalling_sub = signalling.subscribe_signalling_events(room_id).await?;
    let mut key_ring = ParticipantKeyRing::new(local_user_id.clone(), local_device_id.clone())?;

    let msc4140_supported = signalling.supports_delayed_leave().await;

    // Cancel any stale MSC4140 delayed leave left behind by a hard-crashed previous process
    // before publishing active membership and registering a fresh delayed leave.
    let own_state_key = format_call_member_state_key(&local_user_id, &local_device_id);
    if msc4140_supported {
        if let Err(err) = signalling
            .cancel_stale_delayed_leaves(room_id, &own_state_key)
            .await
        {
            tracing::debug!(
                ?err,
                room_id,
                state_key = %own_state_key,
                "Failed cancelling stale MSC4140 delayed leaves; continuing join"
            );
        }
    }

    let initial_expires_ms = resolve_membership_ttl_and_renewal(msc4140_supported).0;
    signalling
        .publish_membership(
            room_id,
            vec![focus.clone()],
            Some(publish_ts_ms),
            initial_expires_ms,
        )
        .await?;

    // Immediately after publishing our active `call.member` state event, register the MSC4140
    // delayed empty `{}` state event (15 s). If the homeserver rejects registration (e.g., 404 /
    // M_UNRECOGNIZED / M_UNSUPPORTED_ROOM_VERSION), gracefully fall back to the short 120 s TTL
    // + 60 s renewal cadence without failing the call or spamming errors.
    let delayed_leave_id = if msc4140_supported {
        match signalling
            .schedule_delayed_leave(room_id, DELAYED_LEAVE_TIMEOUT_MS)
            .await
        {
            Ok(Some(delay_id)) => Some(delay_id),
            Ok(None) => None,
            Err(err) => {
                tracing::debug!(
                    ?err,
                    room_id = %room_id,
                    "MSC4140 delayed leave registration unavailable; falling back to 120 s TTL renewal"
                );
                None
            }
        }
    } else {
        None
    };

    let (active_expires_ms, renewal_period) =
        resolve_membership_ttl_and_renewal(delayed_leave_id.is_some());
    if msc4140_supported && delayed_leave_id.is_none() {
        let _ = signalling
            .publish_membership(
                room_id,
                vec![focus.clone()],
                Some(publish_ts_ms),
                active_expires_ms,
            )
            .await;
    }

    let heartbeat_task = spawn_membership_heartbeat_task(
        Arc::clone(signalling),
        room_id.to_owned(),
        focus.clone(),
        delayed_leave_id.clone(),
        publish_ts_ms,
        active_expires_ms,
        Duration::from_secs(DELAYED_LEAVE_HEARTBEAT_SECS),
        renewal_period,
    );

    let mut cleanup_heartbeat = Some(heartbeat_task);
    let mut cleanup_delayed_leave = delayed_leave_id;
    let mut cleanup_sub = Some(signalling_sub);
    let mut cleanup_session: Option<Box<dyn RtcTransportSession>> = None;
    let mut cleanup_playback: Option<LocalPlaybackSession> = None;
    let mut cleanup_mixer: Option<JoinHandle<()>> = None;
    let mut cleanup_mic: Option<LocalMicSession> = None;

    let setup_res: Result<ActiveCallRuntime, RtcError> = async {
        let openid = signalling.request_openid_token().await?;
        let sfu_req = SfuTokenRequest {
            room: focus.alias.clone(),
            device_id: local_device_id.clone(),
            openid_token: openid,
            member: SfuMemberClaim {
                id: derive_sfu_identity(&local_user_id, &local_device_id),
                claimed_user_id: local_user_id.clone(),
                claimed_device_id: local_device_id.clone(),
            },
        };
        let token_resp = jwt_exchanger
            .exchange_openid_for_jwt(&focus.service_url, &sfu_req)
            .await?;

        let local_sfu_identity = extract_jwt_subject(&token_resp.jwt)
            .unwrap_or_else(|| derive_sfu_identity(&local_user_id, &local_device_id));

        let (session, transport_rx) = transport
            .connect(ConnectRequest {
                sfu_url: token_resp.url,
                jwt: token_resp.jwt,
                local_sfu_identity: local_sfu_identity.clone(),
                enable_e2ee: room_encrypted,
                local_key_index: key_ring.local_key_index(),
                local_key: if room_encrypted {
                    key_ring.local_key_bytes().to_vec()
                } else {
                    Vec::new()
                },
            })
            .await?;
        cleanup_session = Some(session);

        let refreshed_members = signalling
            .fetch_room_members(room_id)
            .await
            .unwrap_or(initial_members);
        if room_encrypted {
            let now = now_ms();
            for member in &refreshed_members {
                if !member.is_expired(now) {
                    key_ring.ensure_known_peer(&member.user_id, &member.device_id);
                }
            }

            // Send our local key to all existing call peers immediately via Olm.
            send_pending_local_keys(room_id, &mut key_ring, signalling).await;
        }

        *lock_unpoisoned(mute_deafen) = (
            state.mic_muted,
            state.deafened,
            state.mic_force_muted_by_room,
        );
        sync_mixer_gains(state, shared_mixer);
        if state.deafened {
            lock_unpoisoned(voice_gate).set_ptt_pressed(false, now_ms());
        }
        audio_device.set_aec_enabled(voice_profile.params().echo_cancellation);
        audio_device.set_mic_testing_active(mic_testing_active.load(Ordering::Acquire));

        #[cfg(feature = "audio-io")]
        let aec_cleanup = {
            let (rev_prod, rev_cons) = rtrb::RingBuffer::<f32>::new(
                crate::audio_io::AEC_REVERSE_RING_CAPACITY_SAMPLES,
            );
            audio_device.set_aec_reverse_ref(Some(rev_cons));
            let sb_tap_rx = soundboard_reverse_tap.map(|tap| {
                let (sb_prod, sb_cons) = rtrb::RingBuffer::<f32>::new(
                    crate::audio_io::AEC_REVERSE_RING_CAPACITY_SAMPLES,
                );
                tap.attach(sb_prod);
                sb_cons
            });
            audio_device.set_aec_playback_reverse_bus(Some(rev_prod), sb_tap_rx);
            let dev_cleanup = Arc::clone(audio_device);
            let sb_cleanup = soundboard_reverse_tap.cloned();
            let cleanup: Box<dyn FnOnce() + Send + Sync> = Box::new(move || {
                dev_cleanup.set_aec_reverse_ref(None);
                dev_cleanup.set_aec_playback_reverse_bus(None, None);
                dev_cleanup.set_mic_testing_active(false);
                if let Some(tap) = sb_cleanup {
                    tap.clear();
                }
            });
            Some(cleanup)
        };

        let playback_session = audio_device
            .start_playback_output()
            .await
            .map_err(|err| {
                RtcError::AudioDevice(crate::voice::classify_audio_device_error(
                    &err.to_string(),
                    false,
                ))
            })?;
        // Playback sink stays unmuted even while deafened so incoming ScreenShareAudio plays.
        playback_session.set_output_muted(false);
        let playback_tx_slot = Arc::new(StdMutex::new(Some(playback_session.frames.clone())));
        cleanup_playback = Some(playback_session);

        let (mixer_cmd_tx, mixer_cmd_rx) = flume::bounded::<MixerTrackCmd>(64);
        let mixer_task = spawn_playback_mixer_task(
            Arc::clone(shared_mixer),
            mixer_cmd_rx,
            Arc::clone(&playback_tx_slot),
            evt_tx.clone(),
            audio_device.reports_device_loss(),
        );
        cleanup_mixer = Some(mixer_task);

        let mic_setup = match override_mic_rx {
            Some(rx) => Ok((rx, None, false)),
            None => match audio_device.start_mic_capture(AudioChannels::Mono).await {
                Ok(mut sess) => match sess.take_receiver() {
                    Some(rx) => Ok((rx, Some(sess), audio_device.reports_device_loss())),
                    None => {
                        sess.stop().await;
                        Err("mic session missing receiver".to_owned())
                    }
                },
                Err(err) => Err(err.to_string()),
            },
        };

        let mic_loopback_tx_slot = Arc::new(StdMutex::new(None));
        let (mic_sfu_tx_slot, mic_pump_task, mic_warning) = match mic_setup {
            Ok((mic_rx, mic_session, report_mic_device_loss)) => {
                cleanup_mic = mic_session;
                let session_ref = cleanup_session.as_mut().ok_or(RtcError::NotConnected)?;
                let mic_sfu_tx = session_ref.publish_microphone(voice_profile).await?;
                if state.effective_mic_muted() {
                    let _ = session_ref.set_microphone_muted(true).await;
                }
                let sfu_slot = Arc::new(StdMutex::new(Some(mic_sfu_tx)));
                let pump = spawn_mic_gate_pump(
                    mic_rx,
                    Arc::clone(&sfu_slot),
                    Arc::clone(voice_gate),
                    Arc::clone(mute_deafen),
                    evt_tx.clone(),
                    report_mic_device_loss,
                    Arc::clone(mic_meter_detail_active),
                    Arc::clone(mic_testing_active),
                    Arc::clone(&mic_loopback_tx_slot),
                );
                (sfu_slot, Some(pump), None)
            }
            Err(raw_err) => {
                let friendly = crate::voice::classify_audio_device_error(&raw_err, true);
                tracing::warn!(
                    raw_error = %raw_err,
                    warning = %friendly,
                    "Microphone capture unavailable during call join; continuing in listen-only mode"
                );
                (Arc::new(StdMutex::new(None)), None, Some(friendly))
            }
        };
        let _ = state.reduce_internal_event(RtcInternalEvent::MicUnavailableChanged {
            warning: mic_warning,
        });

        Ok(ActiveCallRuntime {
            room_id: room_id.to_owned(),
            room_encrypted,
            local_user_id,
            local_device_id,
            local_sfu_identity,
            focus,
            created_ts_ms: publish_ts_ms,
            membership_ttl_ms: active_expires_ms,
            local_joined_ts_ms: publish_ts_ms,
            own_server_ts_anchored: false,
            initial_own_ts_ms,
            min_takeover_baseline_ts_ms: max_preexisting_other_own_ts,
            delayed_leave_id: cleanup_delayed_leave.take(),
            heartbeat_task: cleanup_heartbeat.take(),
            mic_pump_task,
            mic_sfu_tx_slot,
            pending_mic_profile_republish: None,
            mixer_task: cleanup_mixer.take(),
            mixer_cmd_tx,
            mic_session: cleanup_mic.take(),
            mic_loopback_session: None,
            mic_loopback_tx_slot,
            last_published_testing_mic: false,
            playback_session: cleanup_playback.take(),
            playback_tx_slot,
            screenshare_stopper: None,
            screenshare_audio_stopper: None,
            screenshare_audio_watch_task: None,
            dual_slot_status_rx: None,
            local_screenshare_audio_published: false,
            screenshare_generation: 0,
            screenshare_tee_task: None,
            local_preview_attached: false,
            published_remote_video_tracks: HashMap::new(),
            remote_video_tracks: HashMap::new(),
            unsubscribed_remote_video_tracks: BTreeSet::new(),
            published_remote_screenshare_audio_tracks: HashMap::new(),
            remote_screenshare_audio_tracks: HashMap::new(),
            unsubscribed_remote_screenshare_audio_tracks: BTreeSet::new(),
            requested_watch_video_tracks: BTreeSet::new(),
            requested_watch_audio_tracks: BTreeSet::new(),
            tray_paused_video_tracks: BTreeSet::new(),
            signalling_sub: cleanup_sub.take(),
            transport_rx: Some(transport_rx),
            session: cleanup_session.take(),
            key_ring,
            members: refreshed_members,
            pending_unconfirmed_keys: HashMap::new(),
            e2ee_track_errors: HashMap::new(),
            e2ee_error_since: HashMap::new(),
            e2ee_recovery_state: None,
            e2ee_verified_tracks: 0,
            #[cfg(feature = "audio-io")]
            aec_cleanup,
        })
    }
    .await;

    let mut rt = match setup_res {
        Ok(rt) => rt,
        Err(err) => {
            #[cfg(feature = "audio-io")]
            {
                audio_device.set_aec_reverse_ref(None);
                audio_device.set_aec_playback_reverse_bus(None, None);
                audio_device.set_mic_testing_active(false);
                if let Some(tap) = soundboard_reverse_tap {
                    tap.clear();
                }
            }
            if let Some(t) = cleanup_heartbeat.take() {
                t.abort();
                let _ = tokio::time::timeout(TASK_JOIN_TIMEOUT, t).await;
            }
            if let Some(t) = cleanup_mixer.take() {
                t.abort();
                let _ = tokio::time::timeout(TASK_JOIN_TIMEOUT, t).await;
            }
            if let Some(mut mic) = cleanup_mic.take() {
                mic.stop().await;
            }
            if let Some(mut pb) = cleanup_playback.take() {
                pb.stop().await;
            }
            flush_call_retraction(signalling, room_id, cleanup_delayed_leave.take()).await;
            if let Some(mut session) = cleanup_session.take() {
                let _ = tokio::time::timeout(RTC_TEARDOWN_TIMEOUT, session.disconnect()).await;
                drop(session);
                let _ = tokio::task::spawn_blocking(trim_allocator_after_call).await;
            }
            drop(cleanup_sub.take());
            return Err(err);
        }
    };

    let initial_members_snapshot = rt.members.clone();
    if let Some(new_device_id) =
        anchor_local_joined_ts_and_check_takeover(&mut rt, &initial_members_snapshot, now_ms())
    {
        *active = Some(rt);
        return Ok(StartCallOutcome::YieldedDuringConnect {
            room_id: room_id.to_owned(),
            new_device_id,
        });
    }

    let local_sfu_identity = rt.local_sfu_identity.clone();
    let e2ee_status = rt
        .session
        .as_deref()
        .map_or(CallE2eeStatus::Unencrypted, |s| {
            compute_e2ee_status(&rt, s, state)
        });
    let out = state.reduce_internal_event(RtcInternalEvent::TransportConnected {
        room_id: room_id.to_owned(),
        local_participant_id: local_sfu_identity,
        e2ee_status,
    });
    let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;

    // Drain any initial transport events queued right on connect (existing remote participants).
    let mut initial_events = Vec::new();
    if let Some(rx) = rt.transport_rx.as_ref() {
        while let Ok(ev) = rx.try_recv() {
            initial_events.push(ev);
        }
    }
    *active = Some(rt);
    for ev in initial_events {
        let disconnected = handle_transport_event(
            ev,
            state,
            active,
            signalling,
            shared_mixer,
            soundboard_limiter,
            evt_tx,
            false,
        )
        .await;
        if disconnected {
            return Err(RtcError::Transport(
                "transport disconnected during call startup".to_owned(),
            ));
        }
    }

    Ok(StartCallOutcome::Connected)
}

fn validate_incoming_call_keys_structural(
    rt: &ActiveCallRuntime,
    sender_user_id: &str,
    payload: &EncryptionKeysPayload,
) -> Result<(), &'static str> {
    if !rt.room_encrypted {
        return Err("call E2EE is disabled for unencrypted room");
    }
    if payload.room_id.as_deref() != Some(rt.room_id.as_str()) {
        return Err("mismatched or missing room_id");
    }
    if payload.call_id != ROOM_CALL_ID && payload.call_id != DEFAULT_MATRIX_RTC_SLOT_ID {
        return Err("mismatched call_id");
    }
    if sender_user_id.trim().is_empty() {
        return Err("empty sender_user_id");
    }
    if payload.device_id.trim().is_empty() || payload.device_id.trim() != payload.device_id {
        return Err("empty or invalid device_id");
    }
    if payload.keys.is_empty() || payload.keys.len() > MAX_ENCRYPTION_KEYS_PER_PAYLOAD {
        return Err("key count out of bounds");
    }
    if sender_user_id == rt.local_user_id && payload.device_id == rt.local_device_id {
        return Err("self-targeted encryption_keys ignored");
    }
    Ok(())
}

fn is_active_call_member_or_sfu_peer(
    rt: &ActiveCallRuntime,
    state: &RtcState,
    sender_user_id: &str,
    device_id: &str,
    now_ms: u64,
) -> bool {
    let active_in_members = rt
        .members
        .iter()
        .any(|m| !m.is_expired(now_ms) && m.user_id == sender_user_id && m.device_id == device_id);
    let active_in_sfu = state.participants.values().any(|p| {
        p.user_id == sender_user_id && (p.device_id == device_id || p.device_id.is_empty())
    });
    active_in_members || active_in_sfu
}

fn prune_pending_unconfirmed_call_keys(rt: &mut ActiveCallRuntime, ts_ms: u64) {
    rt.pending_unconfirmed_keys.retain(|_, entry| {
        ts_ms.saturating_sub(entry.received_at_ms) <= PENDING_UNCONFIRMED_CALL_KEY_TTL_MS
    });
}

fn buffer_pending_unconfirmed_call_key(
    rt: &mut ActiveCallRuntime,
    sender_user_id: &str,
    payload: EncryptionKeysPayload,
    ts_ms: u64,
) {
    prune_pending_unconfirmed_call_keys(rt, ts_ms);
    let key = (sender_user_id.to_owned(), payload.device_id.clone());
    if !rt.pending_unconfirmed_keys.contains_key(&key)
        && rt.pending_unconfirmed_keys.len() >= MAX_PENDING_UNCONFIRMED_CALL_KEYS
    {
        if let Some(oldest_key) = rt
            .pending_unconfirmed_keys
            .iter()
            .min_by_key(|(_, entry)| entry.received_at_ms)
            .map(|(k, _)| k.clone())
        {
            rt.pending_unconfirmed_keys.remove(&oldest_key);
        }
    }
    rt.pending_unconfirmed_keys.insert(
        key,
        PendingUnconfirmedCallKey {
            payload,
            received_at_ms: ts_ms,
        },
    );
}

async fn install_validated_remote_call_keys(
    rt: &mut ActiveCallRuntime,
    state: &RtcState,
    sender_user_id: &str,
    payload: &EncryptionKeysPayload,
) -> bool {
    let Ok(decoded) = payload.decode_keys() else {
        tracing::warn!(
            sender = %sender_user_id,
            device_id = %payload.device_id,
            "Rejected malformed RTC encryption_keys payload"
        );
        return false;
    };
    let device_id = payload.device_id.clone();
    let key_indices: Vec<u8> = decoded.iter().map(|(idx, _)| *idx).collect();

    // Guard 1: Buffer keys in ParticipantKeyRing even if RemoteParticipant isn't in LiveKit yet.
    let raw_keys: Vec<(u8, Vec<u8>)> = decoded.iter().map(|(idx, k)| (*idx, k.to_vec())).collect();
    let keys_changed = rt
        .key_ring
        .ingest_remote_keys(sender_user_id, &device_id, decoded);
    let _sent_ts_advanced =
        rt.key_ring
            .note_remote_key_sent_ts(sender_user_id, &device_id, payload.sent_ts);
    // Treat an announcement as fresh ONLY when the actual key bytes changed (preserving
    // crash-rejoin refresh when a peer generates new key material at index 0, while stopping
    // identical-key sent_ts ping-pong storms).
    let fresh_announcement = keys_changed;
    let already_applied = rt.key_ring.remote_keys_applied(sender_user_id, &device_id);

    let mut matched_any = false;
    let mut all_ok = true;
    let mut installed_count = 0usize;
    if let Some(session) = rt.session.as_ref() {
        let canonical_id = derive_sfu_identity(sender_user_id, &device_id);
        let mut target_identities: Vec<String> = Vec::with_capacity(2);
        target_identities.push(canonical_id);
        for p in state.participants.values() {
            if p.user_id == sender_user_id && (p.device_id == device_id || p.device_id.is_empty()) {
                matched_any = true;
                if !target_identities.contains(&p.participant_id) {
                    target_identities.push(p.participant_id.clone());
                }
            }
        }

        // Skip redundant KeyProvider writes when identical bytes are already installed.
        if keys_changed || !already_applied {
            for identity in &target_identities {
                for (idx, bytes) in &raw_keys {
                    if let Err(err) = session.set_participant_key(identity, *idx, bytes).await {
                        if matched_any {
                            all_ok = false;
                        }
                        tracing::warn!(
                            %err,
                            participant_id = %identity,
                            key_index = *idx,
                            "Failed installing remote E2EE key"
                        );
                    } else {
                        installed_count += 1;
                    }
                }
            }
            if matched_any && all_ok {
                rt.key_ring
                    .mark_remote_keys_applied(sender_user_id, &device_id);
            }
        }
    }

    if fresh_announcement || installed_count > 0 {
        tracing::info!(
            sender = %sender_user_id,
            device_id = %device_id,
            ?key_indices,
            matched_connected_participant = matched_any,
            fresh_announcement,
            installed_count,
            "Accepted and installed remote RTC E2EE key"
        );
    } else {
        tracing::debug!(
            sender = %sender_user_id,
            device_id = %device_id,
            ?key_indices,
            matched_connected_participant = matched_any,
            "Ignored duplicate remote RTC E2EE key with identical bytes"
        );
    }
    fresh_announcement
}

async fn promote_pending_unconfirmed_call_keys(
    rt: &mut ActiveCallRuntime,
    state: &RtcState,
    ts_ms: u64,
) {
    if rt.pending_unconfirmed_keys.is_empty() {
        return;
    }
    prune_pending_unconfirmed_call_keys(rt, ts_ms);
    let confirmed_keys: Vec<(String, String)> = rt
        .pending_unconfirmed_keys
        .keys()
        .filter(|(uid, did)| is_active_call_member_or_sfu_peer(rt, state, uid, did, ts_ms))
        .cloned()
        .collect();
    for peer_key in confirmed_keys {
        if let Some(entry) = rt.pending_unconfirmed_keys.remove(&peer_key) {
            if validate_incoming_call_keys_structural(rt, &peer_key.0, &entry.payload).is_ok() {
                tracing::debug!(
                    sender = %peer_key.0,
                    device_id = %peer_key.1,
                    "Promoting buffered Olm-verified RTC key after membership/SFU confirmation"
                );
                install_validated_remote_call_keys(rt, state, &peer_key.0, &entry.payload).await;
            }
        }
    }
}

/// Returns the authoritative remote E2EE peer set (`Matrix ∪ LiveKit SFU`): the deduplicated
/// union of non-expired `rt.members` and connected remote `state.participants` with non-empty
/// `(user_id, device_id)` pairs (excluding the local device).
fn collect_authoritative_e2ee_peers(
    rt: &ActiveCallRuntime,
    state: &RtcState,
) -> Vec<(String, String)> {
    let now = now_ms();
    let mut peers: BTreeSet<(String, String)> = BTreeSet::new();

    for m in &rt.members {
        if m.is_expired(now) {
            continue;
        }
        if m.user_id.trim().is_empty() || m.device_id.trim().is_empty() {
            continue;
        }
        if m.user_id == rt.local_user_id && m.device_id == rt.local_device_id {
            continue;
        }
        peers.insert((m.user_id.clone(), m.device_id.clone()));
    }

    for p in state.participants.values() {
        if p.participant_id == rt.local_sfu_identity {
            continue;
        }
        if p.user_id.trim().is_empty() || p.device_id.trim().is_empty() {
            continue;
        }
        if p.user_id == rt.local_user_id && p.device_id == rt.local_device_id {
            continue;
        }
        peers.insert((p.user_id.clone(), p.device_id.clone()));
    }

    peers.into_iter().collect()
}

/// Single reconciliation choke point for `ParticipantKeyRing`: computes the authoritative
/// `Matrix ∪ LiveKit SFU` peer set, reconciles `rt.key_ring`, ALWAYS syncs
/// `session.ratchet_local_key(...)` whenever any peer truly departed, and dispatches pending
/// local keys.
async fn reconcile_e2ee_peers_and_sync_ratchet<S: MatrixRtcSignalling>(
    rt: &mut ActiveCallRuntime,
    state: &RtcState,
    signalling: &Arc<S>,
    evt_tx: &flume::Sender<RtcEvent>,
) -> bool {
    if !rt.room_encrypted {
        return false;
    }
    let peer_pairs = collect_authoritative_e2ee_peers(rt, state);
    match rt.key_ring.reconcile_peers(&peer_pairs) {
        Ok((_joined, left)) => {
            if !left.is_empty() {
                if let Some(session) = rt.session.as_ref() {
                    if let Err(err) = session
                        .ratchet_local_key(
                            rt.key_ring.local_key_index(),
                            rt.key_ring.local_key_bytes(),
                        )
                        .await
                    {
                        tracing::error!(
                            %err,
                            room_id = %rt.room_id,
                            key_index = rt.key_ring.local_key_index(),
                            "Failed ratcheting local LiveKit E2EE key after peer departure"
                        );
                        rt.e2ee_track_errors.insert(
                            rt.local_sfu_identity.clone(),
                            format!("RatchetFailed: {err}"),
                        );
                        let _ = evt_tx
                            .send_async(RtcEvent::ErrorOccurred {
                                scope: "e2ee_ratchet".to_owned(),
                                message: err.to_string(),
                            })
                            .await;
                    } else {
                        rt.e2ee_track_errors.remove(&rt.local_sfu_identity);
                    }
                }
            }
            send_pending_local_keys(&rt.room_id, &mut rt.key_ring, signalling).await;
            true
        }
        Err(err) => {
            tracing::error!(
                %err,
                room_id = %rt.room_id,
                "Failed reconciling E2EE peer key ring"
            );
            let _ = evt_tx
                .send_async(RtcEvent::ErrorOccurred {
                    scope: "e2ee_ratchet".to_owned(),
                    message: err.to_string(),
                })
                .await;
            false
        }
    }
}

fn prune_stale_e2ee_track_errors(rt: &mut ActiveCallRuntime, state: &RtcState) {
    rt.e2ee_track_errors
        .retain(|pid, _| pid == &rt.local_sfu_identity || state.participants.contains_key(pid));
    rt.e2ee_error_since
        .retain(|pid, _| state.participants.contains_key(pid));
}

fn clear_e2ee_recovery_if_locked(rt: &mut ActiveCallRuntime, state: &RtcState) {
    if !rt.room_encrypted {
        rt.e2ee_error_since.clear();
        rt.e2ee_recovery_state = None;
        return;
    }
    if let Some(session) = rt.session.as_ref() {
        if matches!(
            compute_e2ee_status(rt, session.as_ref(), state),
            CallE2eeStatus::Locked { .. }
        ) {
            rt.e2ee_error_since.clear();
            rt.e2ee_recovery_state = None;
        }
    }
}

async fn maybe_run_e2ee_recovery_tick<S: MatrixRtcSignalling>(
    rt: &mut ActiveCallRuntime,
    state: &mut RtcState,
    signalling: &Arc<S>,
    evt_tx: &flume::Sender<RtcEvent>,
    now_instant: Instant,
    now_unix_ms: u64,
) -> bool {
    prune_stale_e2ee_track_errors(rt, state);
    if !rt.room_encrypted {
        rt.e2ee_error_since.clear();
        rt.e2ee_recovery_state = None;
        return false;
    }

    let mut stuck_peers: Vec<(String, String, String)> = Vec::new();
    for p in state.participants.values() {
        if p.participant_id == rt.local_sfu_identity
            || (p.user_id == rt.local_user_id
                && !rt.local_device_id.is_empty()
                && p.device_id == rt.local_device_id)
        {
            continue;
        }
        let has_stuck_track_error = rt
            .e2ee_track_errors
            .get(&p.participant_id)
            .is_some_and(|lbl| lbl.contains("MissingKey") || lbl.contains("DecryptionFailed"));
        let lacks_remote_key = !rt.key_ring.peer_has_remote_keys(&p.user_id, &p.device_id);
        if has_stuck_track_error || lacks_remote_key {
            rt.e2ee_error_since
                .entry(p.participant_id.clone())
                .or_insert(now_instant);
            stuck_peers.push((
                p.participant_id.clone(),
                p.user_id.clone(),
                p.device_id.clone(),
            ));
        } else {
            rt.e2ee_error_since.remove(&p.participant_id);
        }
    }

    if stuck_peers.is_empty() {
        clear_e2ee_recovery_if_locked(rt, state);
        return false;
    }

    let earliest_error = stuck_peers
        .iter()
        .filter_map(|(pid, _, _)| rt.e2ee_error_since.get(pid).copied())
        .min()
        .unwrap_or(now_instant);

    let next_attempt = match rt.e2ee_recovery_state {
        None => {
            if now_instant.saturating_duration_since(earliest_error) < E2EE_RECOVERY_BACKOFFS[0] {
                return false;
            }
            1
        }
        Some((attempts, last_attempt)) => {
            if attempts >= E2EE_RECOVERY_MAX_ATTEMPTS {
                return false;
            }
            let threshold = E2EE_RECOVERY_BACKOFFS
                .get(usize::from(attempts))
                .copied()
                .unwrap_or(E2EE_RECOVERY_BACKOFFS[E2EE_RECOVERY_BACKOFFS.len() - 1]);
            if now_instant.saturating_duration_since(last_attempt) < threshold {
                return false;
            }
            attempts + 1
        }
    };

    rt.e2ee_recovery_state = Some((next_attempt, now_instant));
    tracing::info!(
        room_id = %rt.room_id,
        attempt = next_attempt,
        stuck_peer_count = stuck_peers.len(),
        "Running bounded active-call E2EE recovery"
    );

    // 1. Re-fetch room call.member state, merge live entries into `rt.members`, and promote
    //    any buffered unconfirmed keys.
    let fetched_members = match signalling.fetch_room_members(&rt.room_id).await {
        Ok(fetched) => {
            for member in &fetched {
                if member.is_expired(now_unix_ms) {
                    continue;
                }
                if let Some(existing) = rt
                    .members
                    .iter_mut()
                    .find(|m| m.user_id == member.user_id && m.device_id == member.device_id)
                {
                    *existing = member.clone();
                } else {
                    rt.members.push(member.clone());
                }
            }
            promote_pending_unconfirmed_call_keys(rt, state, now_unix_ms).await;
            Some(fetched)
        }
        Err(err) => {
            tracing::warn!(
                %err,
                room_id = %rt.room_id,
                attempt = next_attempt,
                "E2EE recovery failed fetching room call.member state"
            );
            None
        }
    };

    // 2. If our local membership is missing or within 30 s of expiry in the fetched room state,
    //    republish our cumulative renewed `call.member` so remote MatrixRTC / Element Call peers
    //    re-observe us and push their active ratcheted key.
    let local_needs_republish = match fetched_members.as_ref() {
        Some(fetched) => !fetched.iter().any(|m| {
            m.user_id == rt.local_user_id
                && m.device_id == rt.local_device_id
                && !m.is_expired(now_unix_ms.saturating_add(E2EE_RECOVERY_EXPIRY_MARGIN_MS))
        }),
        None => false,
    };
    if local_needs_republish {
        let (created_ts_ms, renewed_expires_ms) =
            next_membership_renewal_params(rt.created_ts_ms, now_unix_ms, rt.membership_ttl_ms);
        if let Err(err) = signalling
            .publish_membership(
                &rt.room_id,
                vec![rt.focus.clone()],
                Some(created_ts_ms),
                renewed_expires_ms,
            )
            .await
        {
            tracing::warn!(
                %err,
                room_id = %rt.room_id,
                attempt = next_attempt,
                "E2EE recovery failed republishing local m.call.member"
            );
        } else {
            tracing::info!(
                room_id = %rt.room_id,
                attempt = next_attempt,
                renewed_expires_ms,
                "E2EE recovery republished local m.call.member"
            );
        }
    }

    // 3. Ensure all connected SFU peers are in `known_peers`, invalidate local key delivery for
    //    stuck peers, re-send pending local keys, and re-apply any unapplied remote keys.
    let connected_peers: Vec<(String, String, String)> = state
        .participants
        .values()
        .filter(|p| {
            p.participant_id != rt.local_sfu_identity
                && !(p.user_id == rt.local_user_id
                    && !rt.local_device_id.is_empty()
                    && p.device_id == rt.local_device_id)
        })
        .map(|p| {
            let (uid, did) = if !p.user_id.is_empty() && !p.device_id.is_empty() {
                (p.user_id.clone(), p.device_id.clone())
            } else {
                resolve_peer_ids(&p.participant_id, &rt.members)
            };
            (p.participant_id.clone(), uid, did)
        })
        .collect();

    for (_, uid, did) in &connected_peers {
        if !uid.is_empty() && !did.is_empty() {
            rt.key_ring.ensure_known_peer(uid, did);
        }
    }
    for (pid, uid, did) in &stuck_peers {
        let (resolved_uid, resolved_did) = if !uid.is_empty() && !did.is_empty() {
            (uid.clone(), did.clone())
        } else {
            resolve_peer_ids(pid, &rt.members)
        };
        if !resolved_uid.is_empty() && !resolved_did.is_empty() {
            rt.key_ring.ensure_known_peer(&resolved_uid, &resolved_did);
            rt.key_ring
                .invalidate_peer_delivery(&resolved_uid, &resolved_did);
        }
    }
    send_pending_local_keys(&rt.room_id, &mut rt.key_ring, signalling).await;

    if let Some(session) = rt.session.as_ref() {
        for (pid, uid, did) in &connected_peers {
            if uid.is_empty() || did.is_empty() || rt.key_ring.remote_keys_applied(uid, did) {
                continue;
            }
            let keys = rt.key_ring.keys_for_peer(uid, did);
            if keys.is_empty() {
                continue;
            }
            let mut all_ok = true;
            for (idx, bytes) in keys {
                if let Err(err) = session.set_participant_key(pid, idx, &bytes).await {
                    all_ok = false;
                    tracing::warn!(
                        %err,
                        participant_id = %pid,
                        key_index = idx,
                        "E2EE recovery failed re-applying remote key"
                    );
                }
            }
            if all_ok {
                rt.key_ring.mark_remote_keys_applied(uid, did);
            }
        }
    }

    clear_e2ee_recovery_if_locked(rt, state);
    refresh_e2ee_status(state, rt, evt_tx).await;
    true
}

async fn handle_signalling_event<S: MatrixRtcSignalling>(
    ev: SignallingEvent,
    state: &mut RtcState,
    active: &mut Option<ActiveCallRuntime>,
    signalling: &Arc<S>,
    evt_tx: &flume::Sender<RtcEvent>,
) -> Option<(String, String)> {
    let rt = active.as_mut()?;

    match ev {
        SignallingEvent::MembersSnapshot { room_id, members } => {
            if room_id != rt.room_id {
                return None;
            }
            if let Some(new_device_id) =
                anchor_local_joined_ts_and_check_takeover(rt, &members, now_ms())
            {
                return Some((room_id, new_device_id));
            }
            rt.members = members.clone();
            let member_out = state
                .reduce_internal_event(RtcInternalEvent::MatrixMembersUpdated(members.clone()));
            let _ = emit_state_and_errors(
                evt_tx,
                state,
                member_out.state_changed,
                &member_out.edge_events,
            )
            .await;
            if !rt.room_encrypted {
                refresh_e2ee_status(state, rt, evt_tx).await;
                return None;
            }
            if reconcile_e2ee_peers_and_sync_ratchet(rt, state, signalling, evt_tx).await {
                promote_pending_unconfirmed_call_keys(rt, state, now_ms()).await;
                clear_e2ee_recovery_if_locked(rt, state);
                refresh_e2ee_status(state, rt, evt_tx).await;
            }
            None
        }
        SignallingEvent::EncryptedCallKeysReceived {
            sender_user_id,
            payload,
        } => {
            if let Err(reason) =
                validate_incoming_call_keys_structural(rt, &sender_user_id, &payload)
            {
                tracing::warn!(
                    sender = %sender_user_id,
                    device_id = %payload.device_id,
                    room_id = ?payload.room_id,
                    call_id = %payload.call_id,
                    reason,
                    "Rejected incoming RTC encryption_keys event"
                );
                return None;
            }
            if payload.decode_keys().is_err() {
                tracing::warn!(
                    sender = %sender_user_id,
                    device_id = %payload.device_id,
                    "Rejected malformed RTC encryption_keys payload"
                );
                return None;
            }

            let ts = now_ms();
            if !is_active_call_member_or_sfu_peer(
                rt,
                state,
                &sender_user_id,
                &payload.device_id,
                ts,
            ) {
                // Sliding Sync race guard: an Olm-verified to-device key can arrive milliseconds
                // before `m.call.member` state or LiveKit `ParticipantConnected`. Refresh room
                // state once before deciding to defer into the bounded unconfirmed buffer.
                if let Ok(fetched) = signalling.fetch_room_members(&rt.room_id).await {
                    let confirms_sender = fetched.iter().any(|m| {
                        !m.is_expired(ts)
                            && m.user_id == sender_user_id
                            && m.device_id == payload.device_id
                    });
                    if confirms_sender {
                        for m in fetched {
                            if !m.is_expired(ts)
                                && !rt.members.iter().any(|existing| {
                                    existing.user_id == m.user_id
                                        && existing.device_id == m.device_id
                                })
                            {
                                rt.members.push(m);
                            }
                        }
                        let _ =
                            reconcile_e2ee_peers_and_sync_ratchet(rt, state, signalling, evt_tx)
                                .await;
                    }
                }
            }

            if !is_active_call_member_or_sfu_peer(
                rt,
                state,
                &sender_user_id,
                &payload.device_id,
                ts,
            ) {
                tracing::warn!(
                    sender = %sender_user_id,
                    device_id = %payload.device_id,
                    room_id = ?payload.room_id,
                    call_id = %payload.call_id,
                    reason = "sender is not an active member of this call",
                    "Deferred incoming RTC encryption_keys event pending membership/SFU confirmation"
                );
                buffer_pending_unconfirmed_call_key(rt, &sender_user_id, payload, ts);
                return None;
            }

            rt.pending_unconfirmed_keys
                .remove(&(sender_user_id.clone(), payload.device_id.clone()));
            rt.key_ring
                .ensure_known_peer(&sender_user_id, &payload.device_id);
            let had_existing_remote_keys = rt
                .key_ring
                .peer_has_remote_keys(&sender_user_id, &payload.device_id);
            let fresh_announcement =
                install_validated_remote_call_keys(rt, state, &sender_user_id, &payload).await;
            if fresh_announcement && had_existing_remote_keys {
                // The peer may have crashed and rejoined with a fresh in-memory KeyProvider while
                // reusing the same Matrix device_id. Force a re-send of our current local key
                // only when we already held keys for this peer (avoiding a 1-hop resend when our
                // fresh ParticipantKeyRing records a peer's first-ever key right after joining).
                rt.key_ring
                    .invalidate_peer_delivery(&sender_user_id, &payload.device_id);
            }
            send_pending_local_keys(&rt.room_id, &mut rt.key_ring, signalling).await;
            clear_e2ee_recovery_if_locked(rt, state);
            refresh_e2ee_status(state, rt, evt_tx).await;
            None
        }
    }
}

fn sync_remote_screenshare_audio_publication_state(
    participant_id: &str,
    rt: &ActiveCallRuntime,
    state: &mut RtcState,
) -> crate::protocol::RtcReduceOutcome {
    let track_ids: Vec<String> = rt
        .published_remote_screenshare_audio_tracks
        .get(participant_id)
        .map(|set| set.iter().cloned().collect())
        .unwrap_or_default();
    let subscribed = track_ids.iter().any(|tid| {
        rt.remote_screenshare_audio_tracks
            .get(participant_id)
            .is_some_and(|set| set.contains(tid))
    });
    state.reduce_internal_event(RtcInternalEvent::RemoteScreenshareAudioPublicationState {
        participant_id: participant_id.to_owned(),
        track_ids,
        subscribed,
    })
}

/// `true` when `participant_id` has a subscribed or explicitly requested remote screenshare video.
fn participant_is_watching_remote_video(
    remote_video_tracks: &HashMap<String, BTreeSet<String>>,
    requested_watch_video_tracks: &BTreeSet<(String, String)>,
    participant_id: &str,
) -> bool {
    remote_video_tracks
        .get(participant_id)
        .is_some_and(|set| !set.is_empty())
        || requested_watch_video_tracks
            .iter()
            .any(|(pid, _)| pid == participant_id)
}

/// Decides whether a newly published remote `ScreenshareAudio` track is subscribed.
///
/// Auto-watch viewers always subscribe; manual viewers (`auto_watch == false`) subscribe only
/// when they already watch that participant's video, so enabling audio mid-share just works.
/// An explicit Stop Watching (`already_unsubscribed`) always wins.
const fn should_subscribe_published_screenshare_audio(
    auto_watch_screenshares: bool,
    already_unsubscribed: bool,
    participant_watching_video: bool,
) -> bool {
    !already_unsubscribed && (auto_watch_screenshares || participant_watching_video)
}

/// `true` when a `RemoteVideoTrackUnsubscribed` arrived for a track the user still wants watched
/// (rapid Stop Watching -> Watch Stream with the first unsubscribe landing late).
fn should_resubscribe_after_late_video_unsubscribe(
    requested_watch_video_tracks: &BTreeSet<(String, String)>,
    unsubscribed_remote_video_tracks: &BTreeSet<(String, String)>,
    published_remote_video_tracks: &HashMap<String, BTreeSet<String>>,
    participant_id: &str,
    track_id: &str,
) -> bool {
    let key = (participant_id.to_owned(), track_id.to_owned());
    requested_watch_video_tracks.contains(&key)
        && !unsubscribed_remote_video_tracks.contains(&key)
        && published_remote_video_tracks
            .get(participant_id)
            .is_some_and(|set| set.contains(track_id))
}

#[allow(clippy::too_many_arguments)]
fn sync_remote_video_publication_state(
    participant_id: &str,
    rt: &ActiveCallRuntime,
    state: &mut RtcState,
) -> crate::protocol::RtcReduceOutcome {
    let track_ids: Vec<String> = rt
        .published_remote_video_tracks
        .get(participant_id)
        .map(|set| set.iter().cloned().collect())
        .unwrap_or_default();
    let subscribed = track_ids.iter().any(|tid| {
        rt.remote_video_tracks
            .get(participant_id)
            .is_some_and(|set| set.contains(tid))
    });
    state.reduce_internal_event(RtcInternalEvent::RemoteScreenshareVideoPublicationState {
        participant_id: participant_id.to_owned(),
        track_ids,
        subscribed,
    })
}

async fn pause_remote_video_for_tray(rt: &mut ActiveCallRuntime) {
    let mut to_pause: BTreeSet<(String, String)> = BTreeSet::new();
    for (pid, tids) in &rt.remote_video_tracks {
        for tid in tids {
            to_pause.insert((pid.clone(), tid.clone()));
        }
    }
    for key in &rt.requested_watch_video_tracks {
        if rt.unsubscribed_remote_video_tracks.contains(key) {
            continue;
        }
        let is_published = rt
            .published_remote_video_tracks
            .get(&key.0)
            .is_some_and(|set| set.contains(&key.1));
        if is_published {
            to_pause.insert(key.clone());
        }
    }
    if to_pause.is_empty() {
        return;
    }
    rt.tray_paused_video_tracks.extend(to_pause.iter().cloned());
    if let Some(session) = rt.session.as_ref() {
        for (pid, tid) in &to_pause {
            if let Err(err) = session.set_remote_track_subscribed(pid, tid, false).await {
                tracing::warn!(
                    participant_id = %pid,
                    track_id = %tid,
                    %err,
                    "Failed pausing remote video track for tray"
                );
            }
        }
    }
}

async fn resume_remote_video_from_tray(rt: &mut ActiveCallRuntime) {
    let to_resume = std::mem::take(&mut rt.tray_paused_video_tracks);
    if to_resume.is_empty() {
        return;
    }
    if let Some(session) = rt.session.as_ref() {
        for (pid, tid) in to_resume {
            let key = (pid.clone(), tid.clone());
            let still_published = rt
                .published_remote_video_tracks
                .get(&pid)
                .is_some_and(|set| set.contains(&tid));
            let user_unsubscribed = rt.unsubscribed_remote_video_tracks.contains(&key);
            if still_published && !user_unsubscribed {
                // Record intent so if an in-flight `RemoteVideoTrackUnsubscribed` from closing
                // to tray arrives after reopen, auto-watched streams also resubscribe.
                rt.requested_watch_video_tracks.insert(key);
                if let Err(err) = session.set_remote_track_subscribed(&pid, &tid, true).await {
                    tracing::warn!(
                        participant_id = %pid,
                        track_id = %tid,
                        %err,
                        "Failed resuming remote video track after tray restore"
                    );
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_transport_event<S: MatrixRtcSignalling>(
    ev: TransportEvent,
    state: &mut RtcState,
    active: &mut Option<ActiveCallRuntime>,
    signalling: &Arc<S>,
    shared_mixer: &Arc<SharedMixerGains>,
    soundboard_limiter: &mut SoundboardRateLimiter,
    evt_tx: &flume::Sender<RtcEvent>,
    tray_video_paused: bool,
) -> bool {
    let Some(rt) = active.as_mut() else {
        return false;
    };

    match ev {
        TransportEvent::Reconnecting => {
            tracing::info!(room_id = %rt.room_id, "LiveKit transport reconnecting");
            let out = state.reduce_internal_event(RtcInternalEvent::TransportReconnecting);
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            false
        }
        TransportEvent::Reconnected => {
            tracing::info!(room_id = %rt.room_id, "LiveKit transport reconnected");
            let out = state.reduce_internal_event(RtcInternalEvent::TransportReconnected);
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            if let Some(profile) = rt.pending_mic_profile_republish.take() {
                if let Err(err) =
                    republish_mic_track(rt, profile, state.effective_mic_muted()).await
                {
                    let _ = evt_tx
                        .send_async(RtcEvent::ErrorOccurred {
                            scope: "voice_profile".to_owned(),
                            message: err.to_string(),
                        })
                        .await;
                }
            }
            false
        }
        TransportEvent::Disconnected { reason } => {
            let out =
                state.reduce_internal_event(RtcInternalEvent::TransportDisconnected { reason });
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            true
        }
        TransportEvent::ParticipantConnected {
            participant_id,
            display_name,
        } => {
            let (user_id, device_id) = resolve_peer_ids(&participant_id, &rt.members);
            let is_new_remote = state.local_participant_id.as_deref()
                != Some(participant_id.as_str())
                && !state.participants.contains_key(&participant_id);

            if rt.room_encrypted {
                // Guard 1: Flush any buffered Olm keys that arrived before this participant joined SFU.
                if let Some(session) = rt.session.as_ref() {
                    let buffered = if !device_id.is_empty() {
                        rt.key_ring.keys_for_peer(&user_id, &device_id)
                    } else {
                        rt.members
                            .iter()
                            .filter(|m| m.user_id == user_id)
                            .flat_map(|m| rt.key_ring.keys_for_peer(&m.user_id, &m.device_id))
                            .collect()
                    };
                    if !buffered.is_empty() {
                        let mut all_ok = true;
                        for (idx, bytes) in buffered {
                            if let Err(err) = session
                                .set_participant_key(&participant_id, idx, &bytes)
                                .await
                            {
                                all_ok = false;
                                tracing::warn!(
                                    %err,
                                    participant_id = %participant_id,
                                    key_index = idx,
                                    "Failed flushing buffered E2EE key on participant connect"
                                );
                            }
                        }
                        if all_ok && !device_id.is_empty() {
                            rt.key_ring.mark_remote_keys_applied(&user_id, &device_id);
                        }
                    }
                }

                // Ensure late joiner (or reconnected peer) is tracked without evicting any other
                // peer or ratcheting; invalidate prior pre-SFU delivery for newly connected
                // remote peers so they immediately receive our active key upon joining LiveKit.
                if !user_id.is_empty() && !device_id.is_empty() {
                    rt.key_ring.ensure_known_peer(&user_id, &device_id);
                    if is_new_remote {
                        rt.key_ring.invalidate_peer_delivery(&user_id, &device_id);
                    }
                    send_pending_local_keys(&rt.room_id, &mut rt.key_ring, signalling).await;
                }
            }

            if state.active_screenshare.is_some() {
                if let Some(session) = rt.session.as_ref() {
                    session.trigger_screenshare_keyframe_refresh();
                    tracing::debug!(
                        room_id = %rt.room_id,
                        participant_id = %participant_id,
                        "Triggered screenshare frame refresh for late-joining participant"
                    );
                }
            }

            let joined_pid = participant_id.clone();
            let out = state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
                participant_id,
                user_id,
                device_id,
                display_name,
            });
            if rt.room_encrypted {
                promote_pending_unconfirmed_call_keys(rt, state, now_ms()).await;
            }
            sync_mixer_gains(state, shared_mixer);
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            if is_new_remote {
                let _ = evt_tx
                    .send_async(RtcEvent::ParticipantJoined {
                        participant_id: joined_pid,
                    })
                    .await;
            }
            refresh_e2ee_status(state, rt, evt_tx).await;
            false
        }
        TransportEvent::ParticipantDisconnected { participant_id } => {
            let (user_id, device_id) = resolve_peer_ids(&participant_id, &rt.members);
            let _ = rt
                .mixer_cmd_tx
                .try_send(MixerTrackCmd::RemoveParticipant(participant_id.clone()));
            rt.e2ee_track_errors.remove(&participant_id);
            rt.e2ee_error_since.remove(&participant_id);
            rt.e2ee_recovery_state = None;
            rt.published_remote_video_tracks.remove(&participant_id);
            rt.unsubscribed_remote_video_tracks
                .retain(|(pid, _)| pid != &participant_id);
            rt.published_remote_screenshare_audio_tracks
                .remove(&participant_id);
            rt.remote_screenshare_audio_tracks.remove(&participant_id);
            rt.unsubscribed_remote_screenshare_audio_tracks
                .retain(|(pid, _)| pid != &participant_id);
            rt.requested_watch_video_tracks
                .retain(|(pid, _)| pid != &participant_id);
            rt.requested_watch_audio_tracks
                .retain(|(pid, _)| pid != &participant_id);
            rt.tray_paused_video_tracks
                .retain(|(pid, _)| pid != &participant_id);
            let orphaned_video_tracks = rt
                .remote_video_tracks
                .remove(&participant_id)
                .unwrap_or_default();
            let had_active_video = !orphaned_video_tracks.is_empty();
            let was_present_remote = state.local_participant_id.as_deref()
                != Some(participant_id.as_str())
                && state.participants.contains_key(&participant_id);
            let departed_user_id = if !user_id.is_empty() {
                Some(user_id.clone())
            } else {
                state
                    .participants
                    .get(&participant_id)
                    .map(|p| p.user_id.clone())
                    .filter(|u| !u.trim().is_empty())
            };
            let out =
                state.reduce_internal_event(RtcInternalEvent::RemoteParticipantDisconnected {
                    participant_id: participant_id.clone(),
                    user_id: departed_user_id,
                    disconnected_at_ms: now_ms(),
                });
            if rt.room_encrypted {
                let _ = reconcile_e2ee_peers_and_sync_ratchet(rt, state, signalling, evt_tx).await;
                if !user_id.is_empty() && !device_id.is_empty() {
                    // If this device stays in Matrix state and reconnects to the SFU with a fresh
                    // in-memory KeyProvider while reusing the same Matrix device_id, it must
                    // receive our active local key again and we must re-install its remote keys
                    // cleanly into our KeyProvider.
                    rt.key_ring.invalidate_peer_delivery(&user_id, &device_id);
                    rt.key_ring.reset_remote_keys_applied(&user_id, &device_id);
                }
            }
            sync_mixer_gains(state, shared_mixer);
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            if was_present_remote {
                let _ = evt_tx
                    .send_async(RtcEvent::ParticipantLeft {
                        participant_id: participant_id.clone(),
                    })
                    .await;
            }
            refresh_e2ee_status(state, rt, evt_tx).await;
            for track_id in orphaned_video_tracks {
                tracing::debug!(
                    participant_id = %participant_id,
                    track_id = %track_id,
                    "Detaching remote video track after participant disconnect"
                );
                let _ = evt_tx
                    .send_async(RtcEvent::RemoteVideoTrackDetached {
                        participant_id: participant_id.clone(),
                        track_id,
                    })
                    .await;
            }
            if had_active_video {
                let _ = tokio::task::spawn_blocking(trim_allocator_after_call).await;
            }
            false
        }
        TransportEvent::RemoteAudioTrackPublished {
            participant_id,
            track_id,
            role,
        } => {
            if role == AudioTrackRole::ScreenShareAudio {
                let key = (participant_id.clone(), track_id.clone());
                rt.published_remote_screenshare_audio_tracks
                    .entry(participant_id.clone())
                    .or_default()
                    .insert(track_id.clone());
                let already_unsubscribed = rt
                    .unsubscribed_remote_screenshare_audio_tracks
                    .contains(&key);
                let watching_video = participant_is_watching_remote_video(
                    &rt.remote_video_tracks,
                    &rt.requested_watch_video_tracks,
                    &participant_id,
                );
                let should_subscribe = should_subscribe_published_screenshare_audio(
                    state.auto_watch_screenshares,
                    already_unsubscribed,
                    watching_video,
                );
                if should_subscribe {
                    if !state.auto_watch_screenshares {
                        // Manual viewer enabling audio mid-share: mark it requested so the
                        // `RemoteAudioTrackSubscribed` race guard accepts the frames.
                        rt.requested_watch_audio_tracks.insert(key.clone());
                    }
                    if let Some(session) = rt.session.as_ref() {
                        if let Err(err) = session
                            .set_remote_track_subscribed(&participant_id, &track_id, true)
                            .await
                        {
                            tracing::warn!(
                                participant_id = %participant_id,
                                track_id = %track_id,
                                %err,
                                "Failed auto-subscribing remote screenshare audio track"
                            );
                        }
                    }
                } else {
                    rt.unsubscribed_remote_screenshare_audio_tracks.insert(key);
                }
                let out =
                    sync_remote_screenshare_audio_publication_state(&participant_id, rt, state);
                let _ =
                    emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            }
            false
        }
        TransportEvent::RemoteAudioTrackUnpublished {
            participant_id,
            track_id,
            role,
        } => {
            if role == AudioTrackRole::ScreenShareAudio {
                if let Some(set) = rt
                    .published_remote_screenshare_audio_tracks
                    .get_mut(&participant_id)
                {
                    set.remove(&track_id);
                    if set.is_empty() {
                        rt.published_remote_screenshare_audio_tracks
                            .remove(&participant_id);
                    }
                }
                rt.unsubscribed_remote_screenshare_audio_tracks
                    .remove(&(participant_id.clone(), track_id.clone()));
                rt.requested_watch_audio_tracks
                    .remove(&(participant_id.clone(), track_id.clone()));
                let removed_subscribed =
                    match rt.remote_screenshare_audio_tracks.get_mut(&participant_id) {
                        Some(set) => {
                            let removed = set.remove(&track_id);
                            if set.is_empty() {
                                rt.remote_screenshare_audio_tracks.remove(&participant_id);
                            }
                            removed
                        }
                        None => false,
                    };
                if removed_subscribed {
                    let _ = rt.mixer_cmd_tx.try_send(MixerTrackCmd::Remove {
                        participant_id: participant_id.clone(),
                        track_id,
                        role,
                    });
                }
                let out =
                    sync_remote_screenshare_audio_publication_state(&participant_id, rt, state);
                let _ =
                    emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            }
            false
        }
        TransportEvent::RemoteAudioTrackSubscribed {
            participant_id,
            track_id,
            role,
            frames,
        } => {
            if role == AudioTrackRole::ScreenShareAudio {
                // Late-join guard: record the publication even if `TrackPublished` was missed.
                rt.published_remote_screenshare_audio_tracks
                    .entry(participant_id.clone())
                    .or_default()
                    .insert(track_id.clone());
                let key = (participant_id.clone(), track_id.clone());
                let already_active = rt
                    .remote_screenshare_audio_tracks
                    .get(&participant_id)
                    .is_some_and(|set| set.contains(&track_id));
                let blocked = rt
                    .unsubscribed_remote_screenshare_audio_tracks
                    .contains(&key)
                    || (!state.auto_watch_screenshares
                        && !rt.requested_watch_audio_tracks.contains(&key)
                        && !already_active);
                if blocked {
                    drop(frames);
                    if let Some(session) = rt.session.as_ref() {
                        let _ = session
                            .set_remote_track_subscribed(&participant_id, &track_id, false)
                            .await;
                    }
                    let out =
                        sync_remote_screenshare_audio_publication_state(&participant_id, rt, state);
                    let _ =
                        emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events)
                            .await;
                    return false;
                }
                rt.remote_screenshare_audio_tracks
                    .entry(participant_id.clone())
                    .or_default()
                    .insert(track_id.clone());
            }
            let vol_key = state.resolve_volume_key(&participant_id);
            let ov = state.volume_override_for_identity(&participant_id);
            let gain_slots = shared_mixer.get_or_create_slots(&vol_key, ov, state.deafened);
            let _ = rt.mixer_cmd_tx.try_send(MixerTrackCmd::Add {
                participant_id: participant_id.clone(),
                track_id,
                role,
                frames,
                gain_slots,
            });
            if role == AudioTrackRole::ScreenShareAudio {
                let out =
                    sync_remote_screenshare_audio_publication_state(&participant_id, rt, state);
                let _ =
                    emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            }
            false
        }
        TransportEvent::RemoteAudioTrackUnsubscribed {
            participant_id,
            track_id,
            role,
        } => {
            let _ = rt.mixer_cmd_tx.try_send(MixerTrackCmd::Remove {
                participant_id: participant_id.clone(),
                track_id: track_id.clone(),
                role,
            });
            if role == AudioTrackRole::ScreenShareAudio {
                if let Some(set) = rt.remote_screenshare_audio_tracks.get_mut(&participant_id) {
                    set.remove(&track_id);
                    if set.is_empty() {
                        rt.remote_screenshare_audio_tracks.remove(&participant_id);
                    }
                }
                // Keep `published_remote_screenshare_audio_tracks` intact so Watch Stream resumes it.
                let out =
                    sync_remote_screenshare_audio_publication_state(&participant_id, rt, state);
                let _ =
                    emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            }
            false
        }
        TransportEvent::RemoteVideoTrackPublished {
            participant_id,
            track_id,
        } => {
            let key = (participant_id.clone(), track_id.clone());
            rt.published_remote_video_tracks
                .entry(participant_id.clone())
                .or_default()
                .insert(track_id.clone());
            let should_subscribe = state.auto_watch_screenshares
                && !rt.unsubscribed_remote_video_tracks.contains(&key);
            if should_subscribe {
                if tray_video_paused {
                    rt.tray_paused_video_tracks.insert(key);
                } else if let Some(session) = rt.session.as_ref() {
                    if let Err(err) = session
                        .set_remote_track_subscribed(&participant_id, &track_id, true)
                        .await
                    {
                        tracing::warn!(
                            participant_id = %participant_id,
                            track_id = %track_id,
                            %err,
                            "Failed auto-subscribing remote screenshare video track"
                        );
                    }
                }
            } else {
                rt.unsubscribed_remote_video_tracks.insert(key);
            }
            let out = sync_remote_video_publication_state(&participant_id, rt, state);
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            false
        }
        TransportEvent::RemoteVideoTrackUnpublished {
            participant_id,
            track_id,
        } => {
            if let Some(set) = rt.published_remote_video_tracks.get_mut(&participant_id) {
                set.remove(&track_id);
                if set.is_empty() {
                    rt.published_remote_video_tracks.remove(&participant_id);
                }
            }
            rt.unsubscribed_remote_video_tracks
                .remove(&(participant_id.clone(), track_id.clone()));
            rt.requested_watch_video_tracks
                .remove(&(participant_id.clone(), track_id.clone()));
            rt.tray_paused_video_tracks
                .remove(&(participant_id.clone(), track_id.clone()));
            let removed_subscribed = match rt.remote_video_tracks.get_mut(&participant_id) {
                Some(set) => {
                    let removed = set.remove(&track_id);
                    if set.is_empty() {
                        rt.remote_video_tracks.remove(&participant_id);
                    }
                    removed
                }
                None => false,
            };
            let out = sync_remote_video_publication_state(&participant_id, rt, state);
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            if removed_subscribed {
                let _ = evt_tx
                    .send_async(RtcEvent::RemoteVideoTrackDetached {
                        participant_id,
                        track_id,
                    })
                    .await;
                let _ = tokio::task::spawn_blocking(trim_allocator_after_call).await;
            }
            false
        }
        TransportEvent::RemoteVideoTrackSubscribed {
            participant_id,
            track_id,
            frames,
        } => {
            // Late-join guard: record the publication even if `TrackPublished` was missed.
            rt.published_remote_video_tracks
                .entry(participant_id.clone())
                .or_default()
                .insert(track_id.clone());
            let key = (participant_id.clone(), track_id.clone());
            let already_active = rt
                .remote_video_tracks
                .get(&participant_id)
                .is_some_and(|set| set.contains(&track_id));
            let user_blocked = rt.unsubscribed_remote_video_tracks.contains(&key)
                || (!state.auto_watch_screenshares
                    && !rt.requested_watch_video_tracks.contains(&key)
                    && !already_active);
            let paused_by_tray = tray_video_paused && !user_blocked;
            if user_blocked || paused_by_tray {
                drop(frames);
                if paused_by_tray {
                    rt.tray_paused_video_tracks.insert(key);
                }
                if let Some(session) = rt.session.as_ref() {
                    let _ = session
                        .set_remote_track_subscribed(&participant_id, &track_id, false)
                        .await;
                }
                let out = sync_remote_video_publication_state(&participant_id, rt, state);
                let _ =
                    emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
                return false;
            }
            rt.remote_video_tracks
                .entry(participant_id.clone())
                .or_default()
                .insert(track_id.clone());
            let out = sync_remote_video_publication_state(&participant_id, rt, state);
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            let _ = evt_tx
                .send_async(RtcEvent::RemoteVideoTrackAttached {
                    participant_id,
                    track_id,
                    frames,
                })
                .await;
            false
        }
        TransportEvent::RemoteVideoTrackUnsubscribed {
            participant_id,
            track_id,
        } => {
            if let Some(set) = rt.remote_video_tracks.get_mut(&participant_id) {
                set.remove(&track_id);
                if set.is_empty() {
                    rt.remote_video_tracks.remove(&participant_id);
                }
            }
            // Keep `published_remote_video_tracks` intact so Stop Watching retains `[WATCH STREAM]`.
            let out = sync_remote_video_publication_state(&participant_id, rt, state);
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            let _ = evt_tx
                .send_async(RtcEvent::RemoteVideoTrackDetached {
                    participant_id: participant_id.clone(),
                    track_id: track_id.clone(),
                })
                .await;
            // Late unsubscribe from an earlier Stop Watching racing a newer Watch Stream: the
            // SFU-side subscription is now off although the user wants it on, so re-request it.
            if !tray_video_paused
                && should_resubscribe_after_late_video_unsubscribe(
                    &rt.requested_watch_video_tracks,
                    &rt.unsubscribed_remote_video_tracks,
                    &rt.published_remote_video_tracks,
                    &participant_id,
                    &track_id,
                )
            {
                tracing::info!(
                    participant_id = %participant_id,
                    track_id = %track_id,
                    "Late remote video unsubscribe for an actively watched track; resubscribing"
                );
                if let Some(session) = rt.session.as_ref() {
                    if let Err(err) = session
                        .set_remote_track_subscribed(&participant_id, &track_id, true)
                        .await
                    {
                        tracing::warn!(
                            participant_id = %participant_id,
                            track_id = %track_id,
                            %err,
                            "Failed resubscribing remote screenshare video after late unsubscribe"
                        );
                    }
                }
            }
            let _ = tokio::task::spawn_blocking(trim_allocator_after_call).await;
            false
        }
        TransportEvent::LocalScreenshareAudioEnded { reason } => {
            end_local_screenshare_audio_unexpectedly(
                rt,
                state,
                evt_tx,
                "Screenshare audio publishing",
                reason,
            )
            .await;
            false
        }
        TransportEvent::ParticipantSpeakingChanged {
            participant_id,
            speaking,
        } => {
            let out = state.reduce_internal_event(RtcInternalEvent::RemoteParticipantSpeaking {
                participant_id,
                speaking,
            });
            let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            false
        }
        TransportEvent::TrackMuteChanged {
            participant_id,
            role,
            muted,
        } => {
            if role == AudioTrackRole::Voice {
                let out =
                    state.reduce_internal_event(RtcInternalEvent::RemoteParticipantMicMuted {
                        participant_id,
                        muted,
                    });
                let _ =
                    emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
            }
            false
        }
        TransportEvent::E2eeTrackStateChanged {
            participant_id,
            encrypted_ok,
            state_label,
            ..
        } => {
            if encrypted_ok {
                rt.e2ee_track_errors.remove(&participant_id);
                rt.e2ee_error_since.remove(&participant_id);
                rt.e2ee_verified_tracks = rt.e2ee_verified_tracks.saturating_add(1);
                clear_e2ee_recovery_if_locked(rt, state);
            } else {
                rt.e2ee_error_since
                    .entry(participant_id.clone())
                    .or_insert_with(Instant::now);
                rt.e2ee_track_errors.insert(participant_id, state_label);
            }
            refresh_e2ee_status(state, rt, evt_tx).await;
            false
        }
        TransportEvent::DataPacketReceived {
            participant_id,
            topic,
            payload,
            reliable,
            was_encrypted,
        } => {
            if topic.as_deref() == Some(MIC_TEST_DATA_TOPIC) {
                let call_is_encrypted = rt.session.as_ref().is_none_or(|s| s.is_e2ee_enabled());
                if let (Some(pid), Some(testing_mic)) = (
                    participant_id,
                    parse_mic_test_signal(call_is_encrypted, was_encrypted, &payload),
                ) {
                    let out = state.reduce_internal_event(RtcInternalEvent::RemoteMicTestState {
                        participant_id: pid,
                        testing_mic,
                    });
                    return out.state_changed;
                }
                return false;
            }
            if topic.as_deref() != Some(SOUNDBOARD_DATA_TOPIC) {
                return false;
            }
            let call_is_encrypted = rt.session.as_ref().is_none_or(|s| s.is_e2ee_enabled());
            let sender_user_id = participant_id
                .as_deref()
                .map(|pid| resolve_peer_ids(pid, &rt.members).0)
                .unwrap_or_default();

            match evaluate_incoming_soundboard_packet(
                call_is_encrypted,
                reliable,
                was_encrypted,
                &payload,
                &sender_user_id,
                participant_id.as_deref(),
                &state.soundboard_muted_users,
                soundboard_limiter,
                now_ms(),
            ) {
                Ok(valid) => {
                    let _ = evt_tx
                        .send_async(RtcEvent::SoundboardPlayReceived {
                            sender_participant_id: participant_id.unwrap_or_default(),
                            sender_user_id,
                            url: valid.url,
                            shortcode: valid.shortcode,
                            is_local: false,
                        })
                        .await;
                }
                Err(SoundboardRejectReason::UnencryptedInEncryptedCall) => {
                    tracing::warn!(
                        sender = ?participant_id,
                        "SECURITY: Rejected unencrypted m.soundboard.play packet inside encrypted call"
                    );
                    let _ = evt_tx
                        .send_async(RtcEvent::SoundboardPacketRejected {
                            sender_participant_id: participant_id,
                            reason: SoundboardRejectReason::UnencryptedInEncryptedCall
                                .as_code()
                                .to_owned(),
                        })
                        .await;
                }
                Err(reason) => {
                    tracing::debug!(
                        sender = ?participant_id,
                        reason = reason.as_code(),
                        "Rejected incoming m.soundboard.play packet"
                    );
                    let _ = evt_tx
                        .send_async(RtcEvent::SoundboardPacketRejected {
                            sender_participant_id: participant_id,
                            reason: reason.as_code().to_owned(),
                        })
                        .await;
                }
            }
            false
        }
    }
}

async fn send_pending_local_keys<S: MatrixRtcSignalling>(
    room_id: &str,
    key_ring: &mut ParticipantKeyRing,
    signalling: &Arc<S>,
) {
    let pending = key_ring.peers_needing_local_key();
    if pending.is_empty() {
        return;
    }
    let key_index = key_ring.local_key_index();
    let payload = key_ring.build_local_key_payload(room_id, now_ms());
    tracing::debug!(
        room_id,
        recipient_count = pending.len(),
        key_index,
        "Distributing local RTC E2EE key to call peers"
    );
    match signalling
        .send_encrypted_call_keys(room_id, &pending, &payload)
        .await
    {
        Ok(failed) => {
            let succeeded: Vec<(String, String)> = pending
                .into_iter()
                .filter(|p| !failed.contains(p))
                .collect();
            if !failed.is_empty() {
                tracing::warn!(
                    room_id,
                    failed_count = failed.len(),
                    succeeded_count = succeeded.len(),
                    key_index,
                    "Partial failure delivering local RTC E2EE key to peer devices; will retry"
                );
            }
            key_ring.mark_delivered(&succeeded, key_index);
        }
        Err(err) => {
            tracing::warn!(
                ?err,
                room_id,
                key_index,
                "Failed sending encrypted call keys to peer devices"
            );
        }
    }
}

fn tick_local_key_retry(retry_ticks: &mut u64, has_pending_peers: bool) -> bool {
    if !has_pending_peers {
        *retry_ticks = 0;
        return false;
    }
    *retry_ticks = retry_ticks.wrapping_add(1);
    if *retry_ticks >= LOCAL_KEY_RETRY_INTERVAL_SECS {
        *retry_ticks = 0;
        true
    } else {
        false
    }
}

async fn refresh_e2ee_status(
    state: &mut RtcState,
    rt: &ActiveCallRuntime,
    evt_tx: &flume::Sender<RtcEvent>,
) {
    let Some(session) = rt.session.as_ref() else {
        return;
    };
    let status = compute_e2ee_status(rt, session.as_ref(), state);
    let verified_peers = rt
        .members
        .iter()
        .filter(|m| {
            !rt.key_ring
                .keys_for_peer(&m.user_id, &m.device_id)
                .is_empty()
        })
        .map(CallMemberRecord::peer_key)
        .collect();
    let out = state.reduce_internal_event(RtcInternalEvent::E2eeStatusUpdated {
        status,
        verified_peers,
    });
    let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
}

/// Counts `(keys_installed, expected_peers)` over connected remote SFU participants only.
///
/// Stale/ghost `m.call.member` records that are not connected to the LiveKit SFU cannot inflate
/// `expected_peers` and pin `[E2EE: SYNCING]`; every connected SFU peer without a key still counts
/// as expected-but-uninstalled so fail-closed negotiation behavior is preserved.
fn live_e2ee_peer_counts(rt: &ActiveCallRuntime, state: &RtcState) -> (usize, usize) {
    let mut installed = 0usize;
    let mut expected = 0usize;
    let mut seen: BTreeSet<(String, String)> = BTreeSet::new();
    for p in state.participants.values() {
        if p.participant_id == rt.local_sfu_identity
            || (p.user_id == rt.local_user_id
                && !rt.local_device_id.is_empty()
                && p.device_id == rt.local_device_id)
        {
            continue;
        }
        if !seen.insert((p.user_id.clone(), p.device_id.clone())) {
            continue;
        }
        expected += 1;
        if rt.key_ring.peer_has_remote_keys(&p.user_id, &p.device_id) {
            installed += 1;
        }
    }
    (installed, expected)
}

fn compute_e2ee_status(
    rt: &ActiveCallRuntime,
    session: &dyn RtcTransportSession,
    state: &RtcState,
) -> CallE2eeStatus {
    if !session.is_e2ee_enabled() {
        return CallE2eeStatus::Unencrypted;
    }
    let (installed, expected) = live_e2ee_peer_counts(rt, state);
    if let Some((pid, err_label)) = rt.e2ee_track_errors.iter().next() {
        // `MissingKey` during initial handshake is NegotiatingKeys; hard crypto failures are Error.
        if err_label.contains("MissingKey") || err_label.contains("New") {
            return CallE2eeStatus::NegotiatingKeys {
                keys_installed: installed,
                expected_peers: expected,
            };
        }
        return CallE2eeStatus::Error {
            reason: format!("{pid}: {err_label}"),
        };
    }
    if expected > 0 && installed < expected {
        return CallE2eeStatus::NegotiatingKeys {
            keys_installed: installed,
            expected_peers: expected,
        };
    }
    CallE2eeStatus::Locked {
        cipher: "AES-GCM".to_owned(),
        peers_verified: installed,
    }
}

/// Resolves the `(expires_ms, renewal_period)` policy for active `call.member` state events:
/// - MSC4140 active: 30 min TTL + 15 min renewal (crashes clear in 15 s with zero state-DAG bloat).
/// - Fallback (no MSC4140): 120 s TTL + 60 s renewal.
#[inline]
const fn resolve_membership_ttl_and_renewal(msc4140_active: bool) -> (u64, Duration) {
    if msc4140_active {
        (
            MSC4140_MEMBERSHIP_EXPIRES_MS,
            Duration::from_secs(MSC4140_MEMBERSHIP_RENEWAL_SECS),
        )
    } else {
        (
            FALLBACK_MEMBERSHIP_EXPIRES_MS,
            Duration::from_secs(FALLBACK_MEMBERSHIP_RENEWAL_SECS),
        )
    }
}

fn next_membership_renewal_params(
    initial_created_ts_ms: u64,
    renewal_now_ms: u64,
    ttl_ms: u64,
) -> (u64, u64) {
    let renewed_expires_ms = renewal_now_ms
        .saturating_sub(initial_created_ts_ms)
        .saturating_add(ttl_ms)
        .max(ttl_ms);
    (initial_created_ts_ms, renewed_expires_ms)
}

#[allow(clippy::too_many_arguments)]
fn spawn_membership_heartbeat_task<S: MatrixRtcSignalling>(
    signalling: Arc<S>,
    room_id: String,
    focus: LivekitFocusSpec,
    delayed_leave_id: Option<String>,
    initial_ts_ms: u64,
    expires_ms: u64,
    delayed_leave_period: Duration,
    renewal_period: Duration,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut renewal_interval =
            tokio::time::interval_at(tokio::time::Instant::now() + renewal_period, renewal_period);
        renewal_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        if let Some(delay_id) = delayed_leave_id {
            let mut delayed_interval = tokio::time::interval_at(
                tokio::time::Instant::now() + delayed_leave_period,
                delayed_leave_period,
            );
            delayed_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            loop {
                tokio::select! {
                    _ = delayed_interval.tick() => {
                        let _ = signalling.restart_delayed_leave(&delay_id).await;
                    }
                    _ = renewal_interval.tick() => {
                        let (refreshed_ts_ms, renewed_expires_ms) =
                            next_membership_renewal_params(initial_ts_ms, now_ms(), expires_ms);
                        if let Err(err) = signalling
                            .publish_membership(
                                &room_id,
                                vec![focus.clone()],
                                Some(refreshed_ts_ms),
                                renewed_expires_ms,
                            )
                            .await
                        {
                            tracing::warn!(%err, room_id = %room_id, "Periodic m.call.member renewal failed");
                        }
                    }
                }
            }
        } else {
            loop {
                renewal_interval.tick().await;
                let (refreshed_ts_ms, renewed_expires_ms) =
                    next_membership_renewal_params(initial_ts_ms, now_ms(), expires_ms);
                if let Err(err) = signalling
                    .publish_membership(
                        &room_id,
                        vec![focus.clone()],
                        Some(refreshed_ts_ms),
                        renewed_expires_ms,
                    )
                    .await
                {
                    tracing::warn!(%err, room_id = %room_id, "Periodic m.call.member renewal failed");
                }
            }
        }
    })
}

async fn republish_mic_track(
    rt: &mut ActiveCallRuntime,
    profile: VoiceProfile,
    muted: bool,
) -> Result<(), RtcError> {
    let Some(session) = rt.session.as_mut() else {
        return Ok(());
    };
    // Clear the shared sender BEFORE awaiting unpublish/publish so `spawn_mic_gate_pump`
    // observes `None` instead of sending into a dropped receiver, and mute before teardown
    // so there is no unmuted flash.
    *lock_unpoisoned(&rt.mic_sfu_tx_slot) = None;
    let _ = session.set_microphone_muted(true).await;
    let mic_sfu_tx = session.publish_microphone(profile).await?;
    if muted {
        let _ = session.set_microphone_muted(true).await;
    }
    *lock_unpoisoned(&rt.mic_sfu_tx_slot) = Some(mic_sfu_tx);
    Ok(())
}

#[inline]
fn should_forward_preview_frame(
    last_forwarded: &mut Option<tokio::time::Instant>,
    now: tokio::time::Instant,
    min_interval: Duration,
) -> bool {
    if last_forwarded.is_none_or(|prev| now.saturating_duration_since(prev) >= min_interval) {
        *last_forwarded = Some(now);
        true
    } else {
        false
    }
}

/// Tees raw captured screenshare video frames to both the LiveKit encode pipeline and
/// (only when `preview_enabled` is `true`, capped at <= 15 FPS) a 1-slot drop-oldest local
/// preview receiver.
///
/// Moves `Arc`-wrapped frames into `encode_tx` and (when preview is enabled & unthrottled) shares
/// the same allocation with `preview_tx` via `Arc::clone` â€” zero full-frame `Vec<u8>` clones.
/// Emits `(gen)` on `ended_tx` if `src` closes cleanly (e.g., external compositor/portal stop).
fn spawn_screenshare_preview_tee(
    src: FrameReceiver<RawVideoFrame>,
    encode_tx: FrameSender<Arc<RawVideoFrame>>,
    preview_tx: FrameSender<Arc<RawVideoFrame>>,
    preview_enabled: Arc<AtomicBool>,
    ended_tx: Option<(flume::Sender<u64>, u64)>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut src_closed_unexpectedly = true;
        let mut last_preview_forwarded: Option<tokio::time::Instant> = None;
        while let Some(frame) = src.recv().await {
            let shared = Arc::new(frame);
            if preview_enabled.load(Ordering::Acquire) {
                if should_forward_preview_frame(
                    &mut last_preview_forwarded,
                    tokio::time::Instant::now(),
                    LOCAL_PREVIEW_MIN_INTERVAL,
                ) {
                    let _ = preview_tx.send_drop_oldest(Arc::clone(&shared));
                }
            } else {
                // Reset immediately so re-enabling preview displays the very next frame.
                last_preview_forwarded = None;
            }
            if encode_tx.send_drop_oldest(shared).is_err() {
                src_closed_unexpectedly = false;
                break;
            }
        }
        if src_closed_unexpectedly {
            if let Some((tx, gen)) = ended_tx {
                let _ = tx.try_send(gen);
            }
        }
    })
}

struct ScreenshareStartOutcome {
    effective_plan: ResolvedScreensharePlan,
    audio_active: bool,
    audio_warning: Option<String>,
}

/// Ends local screenshare audio after its capture or outbound pump died, keeping video live.
///
/// No-op unless screenshare audio is currently published, so late / duplicate notifications from
/// the capture watcher and the LiveKit pump never double-stop or flip UI state twice.
async fn end_local_screenshare_audio_unexpectedly(
    rt: &mut ActiveCallRuntime,
    state: &mut RtcState,
    evt_tx: &flume::Sender<RtcEvent>,
    stage: &'static str,
    maybe_err: Option<String>,
) -> bool {
    if !rt.local_screenshare_audio_published {
        return false;
    }
    let warn_msg = match maybe_err {
        Some(reason) => format!("{stage} stopped ({reason}); video screenshare remains active"),
        None => format!("{stage} disconnected; video screenshare remains active"),
    };
    tracing::warn!(
        event = "screenshare_audio_stopped_unexpectedly",
        generation = rt.screenshare_generation,
        message = %warn_msg,
        "Screenshare audio stream exited unexpectedly"
    );
    stop_screenshare_audio_only(rt, "unexpected_end").await;
    let out =
        state.reduce_internal_event(RtcInternalEvent::LocalScreenshareAudioState { active: false });
    let _ = emit_state_and_errors(evt_tx, state, out.state_changed, &out.edge_events).await;
    let _ = evt_tx
        .send_async(RtcEvent::ErrorOccurred {
            scope: "screenshare_audio".to_owned(),
            message: warn_msg,
        })
        .await;
    true
}

fn spawn_screenshare_audio_ended_watcher(
    ended_rx: flume::Receiver<Option<String>>,
    notify_tx: flume::Sender<(u64, Option<String>)>,
    generation: u64,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        if let Ok(reason) = ended_rx.recv_async().await {
            let _ = notify_tx.try_send((generation, reason));
        }
    })
}

#[allow(clippy::too_many_arguments)]
async fn start_or_restart_screenshare<S: MatrixRtcSignalling, C: ScreenshareCaptureProvider>(
    rt: &mut ActiveCallRuntime,
    plan: &ResolvedScreensharePlan,
    signalling: &Arc<S>,
    provider: &Arc<C>,
    local_preview_enabled: &Arc<AtomicBool>,
    screenshare_ended_tx: &flume::Sender<u64>,
    screenshare_audio_ended_tx: &flume::Sender<(u64, Option<String>)>,
    evt_tx: &flume::Sender<RtcEvent>,
    telemetry_agg: &mut TelemetryAggregator,
) -> Result<ScreenshareStartOutcome, RtcError> {
    stop_screenshare_streams(rt, evt_tx, telemetry_agg, false, "restart").await;
    rt.screenshare_generation = rt.screenshare_generation.wrapping_add(1);
    let gen = rt.screenshare_generation;

    let streams = provider.start_capture(plan).await?;
    rt.screenshare_stopper = streams.stopper;
    rt.screenshare_audio_stopper = streams.audio_stopper;
    rt.dual_slot_status_rx = streams.dual_slot_status;
    let audio_warning = streams.audio_warning;

    let mut effective_plan = plan.clone();
    let mut audio_active = false;
    let mut encode_tx_ready: Option<FrameSender<Arc<RawVideoFrame>>> = None;

    let res: Result<(), RtcError> = async {
        let Some(session) = rt.session.as_mut() else {
            return Err(RtcError::NotConnected);
        };

        let (encode_tx, encode_rx) =
            frame_channel::<Arc<RawVideoFrame>>(DEFAULT_VIDEO_QUEUE_CAPACITY);
        match session
            .publish_screenshare_video(ScreenshareVideoPublishSpec {
                plan: effective_plan.clone(),
                frames: encode_rx,
            })
            .await
        {
            Ok(()) => {
                encode_tx_ready = Some(encode_tx);
            }
            Err(hw_err) => {
                if let Some(sw_plan) =
                    build_software_fallback_plan(&effective_plan, &hw_err.to_string())
                {
                    tracing::warn!(
                        room_id = %rt.room_id,
                        preferred = ?effective_plan.selected_encoder.backend,
                        selected = ?sw_plan.selected_encoder.backend,
                        codec = sw_plan.config.codec.label(),
                        fallback_reason = ?sw_plan.fallback_reason,
                        error = %hw_err,
                        "Hardware screenshare publish failed; falling back to software encoder"
                    );
                    let _ = session.unpublish_screenshare_video().await;
                    let (sw_encode_tx, sw_encode_rx) =
                        frame_channel::<Arc<RawVideoFrame>>(DEFAULT_VIDEO_QUEUE_CAPACITY);
                    session
                        .publish_screenshare_video(ScreenshareVideoPublishSpec {
                            plan: sw_plan.clone(),
                            frames: sw_encode_rx,
                        })
                        .await?;
                    effective_plan = sw_plan;
                    encode_tx_ready = Some(sw_encode_tx);
                } else {
                    return Err(hw_err);
                }
            }
        }

        if effective_plan.config.include_system_audio {
            if let Some(audio) = streams.audio {
                session
                    .publish_screenshare_audio(ScreenshareAudioPublishSpec { frames: audio })
                    .await?;
                rt.local_screenshare_audio_published = true;
                if let Some(ended_rx) = streams.audio_ended {
                    rt.screenshare_audio_watch_task = Some(spawn_screenshare_audio_ended_watcher(
                        ended_rx,
                        screenshare_audio_ended_tx.clone(),
                        gen,
                    ));
                }
                audio_active = true;
                tracing::info!(
                    event = "screenshare_audio_started",
                    room_id = %rt.room_id,
                    sample_rate_hz = CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                    channels = 2u32,
                    "screenshare_audio_started"
                );
            }
        }
        Ok(())
    }
    .await;

    if let Err(err) = res {
        tracing::warn!(
            room_id = %rt.room_id,
            backend = ?effective_plan.selected_encoder.backend,
            codec = effective_plan.config.codec.label(),
            error = %err,
            "Screenshare start failed"
        );
        stop_screenshare_streams(rt, evt_tx, telemetry_agg, true, "start_failed").await;
        Err(err)
    } else {
        let Some(encode_tx) = encode_tx_ready else {
            stop_screenshare_streams(rt, evt_tx, telemetry_agg, true, "start_failed").await;
            return Err(RtcError::Transport(
                "screenshare video encode channel missing after publish".to_owned(),
            ));
        };
        let (preview_tx, preview_rx) = frame_channel::<Arc<RawVideoFrame>>(1);
        rt.screenshare_tee_task = Some(spawn_screenshare_preview_tee(
            streams.video,
            encode_tx,
            preview_tx,
            Arc::clone(local_preview_enabled),
            Some((screenshare_ended_tx.clone(), gen)),
        ));

        if rt.room_encrypted {
            send_pending_local_keys(&rt.room_id, &mut rt.key_ring, signalling).await;
        }

        tracing::info!(
            room_id = %rt.room_id,
            codec = effective_plan.config.codec.label(),
            resolution = effective_plan.config.resolution.label(),
            fps = effective_plan.config.fps.as_u32(),
            bitrate_bps = effective_plan.config.max_bitrate_bps,
            backend = ?effective_plan.selected_encoder.backend,
            fallback_reason = ?effective_plan.fallback_reason,
            room_encrypted = rt.room_encrypted,
            include_system_audio = effective_plan.config.include_system_audio,
            "Screenshare started"
        );
        rt.local_preview_attached = true;
        let _ = evt_tx
            .send_async(RtcEvent::LocalScreensharePreviewAttached { frames: preview_rx })
            .await;
        Ok(ScreenshareStartOutcome {
            effective_plan,
            audio_active,
            audio_warning,
        })
    }
}

async fn enable_screenshare_audio<C: ScreenshareCaptureProvider>(
    rt: &mut ActiveCallRuntime,
    provider: &Arc<C>,
    screenshare_audio_ended_tx: &flume::Sender<(u64, Option<String>)>,
) -> Result<Option<String>, RtcError> {
    stop_screenshare_audio_only(rt, "restart").await;

    let mut captured = provider.start_audio_capture().await?;
    let publish_res = match rt.session.as_mut() {
        Some(session) => {
            session
                .publish_screenshare_audio(ScreenshareAudioPublishSpec {
                    frames: captured.frames,
                })
                .await
        }
        None => Err(RtcError::NotConnected),
    };

    if let Err(err) = publish_res {
        if let Some(stopper) = captured.stopper.as_mut() {
            stopper.stop_async().await;
        }
        return Err(err);
    }

    rt.screenshare_audio_stopper = captured.stopper;
    rt.local_screenshare_audio_published = true;
    if let Some(ended_rx) = captured.ended {
        rt.screenshare_audio_watch_task = Some(spawn_screenshare_audio_ended_watcher(
            ended_rx,
            screenshare_audio_ended_tx.clone(),
            rt.screenshare_generation,
        ));
    }
    tracing::info!(
        event = "screenshare_audio_started",
        room_id = %rt.room_id,
        sample_rate_hz = CANONICAL_AUDIO_SAMPLE_RATE_HZ,
        channels = 2u32,
        "screenshare_audio_started"
    );
    Ok(captured.warning)
}

async fn stop_screenshare_audio_only(rt: &mut ActiveCallRuntime, reason: &'static str) {
    if let Some(watch) = rt.screenshare_audio_watch_task.take() {
        watch.abort();
    }
    let mut audio_stopper = rt.screenshare_audio_stopper.take();
    // Evaluate `std::mem::take` unconditionally so `||` short-circuiting never leaves
    // `local_screenshare_audio_published` stuck `true` and causes a duplicate stop log on leave.
    let was_published = std::mem::take(&mut rt.local_screenshare_audio_published);
    let had_audio = audio_stopper.is_some() || was_published;
    let session_opt = rt.session.as_mut();

    let stop_audio = async {
        if let Some(stopper) = audio_stopper.as_mut() {
            stopper.stop_async().await;
        }
    };
    let unpublish_audio = async {
        if let Some(session) = session_opt {
            if tokio::time::timeout(RTC_TEARDOWN_TIMEOUT, session.unpublish_screenshare_audio())
                .await
                .is_err()
            {
                tracing::warn!("Timed out unpublishing screenshare audio track");
            }
        }
    };
    tokio::join!(stop_audio, unpublish_audio);
    drop(audio_stopper);

    if had_audio {
        tracing::info!(
            event = "screenshare_audio_stopped",
            room_id = %rt.room_id,
            reason,
            "screenshare_audio_stopped"
        );
    }
}

async fn stop_screenshare_streams(
    rt: &mut ActiveCallRuntime,
    evt_tx: &flume::Sender<RtcEvent>,
    telemetry_agg: &mut TelemetryAggregator,
    reclaim_heap: bool,
    reason: &'static str,
) {
    // Advance generation before aborting the tee so any closing capture source from this
    // controlled teardown cannot re-trigger external-stop handling.
    rt.screenshare_generation = rt.screenshare_generation.wrapping_add(1);

    if let Some(watch) = rt.screenshare_audio_watch_task.take() {
        watch.abort();
    }
    rt.dual_slot_status_rx = None;
    let mut stopper = rt.screenshare_stopper.take();
    let mut audio_stopper = rt.screenshare_audio_stopper.take();
    let was_published = std::mem::take(&mut rt.local_screenshare_audio_published);
    let had_audio = audio_stopper.is_some() || was_published;

    let had_work = rt.screenshare_tee_task.is_some()
        || stopper.is_some()
        || had_audio
        || rt.local_preview_attached;
    if had_work {
        tracing::info!(room_id = %rt.room_id, reason, "StopScreenshare teardown started");
    }

    if let Some(tee) = rt.screenshare_tee_task.take() {
        tee.abort();
        let _ = tokio::time::timeout(TASK_JOIN_TIMEOUT, tee).await;
    }

    // Run OS capture teardown immediately and concurrently with bounded LiveKit unpublish
    // so a dropped network connection can never stall or skip OS screencast teardown.
    let session_opt = rt.session.as_mut();

    let stop_capture = async {
        let stop_video = async {
            if let Some(s) = stopper.as_mut() {
                s.stop_async().await;
            }
        };
        let stop_audio = async {
            if let Some(s) = audio_stopper.as_mut() {
                s.stop_async().await;
            }
        };
        tokio::join!(stop_audio, stop_video);
    };
    let unpublish_lk = async {
        if let Some(session) = session_opt {
            if tokio::time::timeout(RTC_TEARDOWN_TIMEOUT, session.unpublish_screenshare_audio())
                .await
                .is_err()
            {
                tracing::warn!("Timed out unpublishing screenshare audio track");
            }
            if tokio::time::timeout(RTC_TEARDOWN_TIMEOUT, session.unpublish_screenshare_video())
                .await
                .is_err()
            {
                tracing::warn!("Timed out unpublishing screenshare video track");
            }
        }
    };

    tokio::join!(stop_capture, unpublish_lk);
    drop(audio_stopper);
    drop(stopper);
    telemetry_agg.clear_video();

    if had_audio {
        tracing::info!(
            event = "screenshare_audio_stopped",
            room_id = %rt.room_id,
            reason,
            "screenshare_audio_stopped"
        );
    }

    if std::mem::take(&mut rt.local_preview_attached) {
        let _ = evt_tx
            .send_async(RtcEvent::LocalScreensharePreviewDetached)
            .await;
    }

    if reason == "leave_call" {
        // Full call teardown trims again after dropping the session/runtime. Keep this trim
        // detached so `session.disconnect()` runs before yielding back to the actor loop or
        // callers observing disconnect completion.
        drop(tokio::task::spawn_blocking(trim_allocator_after_call));
    } else if reason != "restart" {
        // Return freed capture/encoder arenas to the OS promptly while staying in the call.
        let _ = tokio::task::spawn_blocking(trim_allocator_after_call).await;
    } else if had_work && reclaim_heap {
        let _ = tokio::task::spawn_blocking(ratrix_media::reclaim_os_heap_memory).await;
    }

    if had_work {
        tracing::info!(room_id = %rt.room_id, reason, "StopScreenshare teardown completed");
    }
}

/// Trims glibc arenas after a call session has been fully dropped.
///
/// `ratrix-rtc` inherits `unsafe_code = "forbid"` from the workspace lints, so this helper
/// delegates to `ratrix_media::reclaim_os_heap_memory` (the documented Linux glibc
/// `malloc_trim(0)` FFI; a no-op on Windows and non-GNU targets). Always run it off the async
/// runtime via `spawn_blocking`, after the `LiveKitSession` (and its `LkRuntime`) is dropped.
#[inline]
pub(crate) fn trim_allocator_after_call() {
    ratrix_media::reclaim_os_heap_memory();
}

#[inline]
pub(crate) fn trim_idle_process_memory() {
    ratrix_media::reclaim_idle_process_memory();
}

/// Flushes our `call.member` `{}` retraction and MSC4140 delayed-leave cancellation concurrently
/// under a single bounded `1.5 s` timeout so clean leave, forced disconnect, and shutdown never
/// leave zombie memberships or stall teardown.
async fn flush_call_retraction<S: MatrixRtcSignalling>(
    signalling: &Arc<S>,
    room_id: &str,
    delayed_leave_id: Option<String>,
) {
    let _ = tokio::time::timeout(CALL_RETRACTION_FLUSH_TIMEOUT, async {
        if let Some(delay_id) = delayed_leave_id {
            let (_, _) = tokio::join!(
                signalling.cancel_delayed_leave(&delay_id),
                signalling.clear_membership(room_id),
            );
        } else {
            let _ = signalling.clear_membership(room_id).await;
        }
    })
    .await;
}

async fn teardown_active_call<S: MatrixRtcSignalling>(
    active: &mut Option<ActiveCallRuntime>,
    signalling: &Arc<S>,
    shared_mixer: &Arc<SharedMixerGains>,
    evt_tx: &flume::Sender<RtcEvent>,
    telemetry_agg: &mut TelemetryAggregator,
    is_shutdown: bool,
) {
    let Some(mut rt) = active.take() else {
        return;
    };
    let room_id = rt.room_id.clone();
    if let Some(t) = rt.heartbeat_task.take() {
        t.abort();
        let _ = tokio::time::timeout(TASK_JOIN_TIMEOUT, t).await;
    }
    // Flush our `call.member` `{}` retraction and MSC4140 cancel immediately (bounded to 1.5 s)
    // BEFORE LiveKit/media teardown so a slow WebRTC disconnect or app shutdown never drops it.
    flush_call_retraction(signalling, &rt.room_id, rt.delayed_leave_id.take()).await;
    if let Some(t) = rt.mic_pump_task.take() {
        t.abort();
        let _ = tokio::time::timeout(TASK_JOIN_TIMEOUT, t).await;
    }
    if let Some(t) = rt.mixer_task.take() {
        t.abort();
        let _ = tokio::time::timeout(TASK_JOIN_TIMEOUT, t).await;
    }
    stop_screenshare_streams(&mut rt, evt_tx, telemetry_agg, false, "leave_call").await;
    *lock_unpoisoned(&rt.mic_loopback_tx_slot) = None;
    if let Some(mut lb) = rt.mic_loopback_session.take() {
        lb.stop().await;
    }
    if rt.last_published_testing_mic {
        rt.last_published_testing_mic = false;
        if let Some(session) = rt.session.as_ref() {
            let _ = tokio::time::timeout(
                Duration::from_millis(500),
                session.send_ephemeral_data(
                    MIC_TEST_DATA_TOPIC.to_owned(),
                    encode_mic_test_signal(false),
                ),
            )
            .await;
        }
    }
    if let Some(mut mic) = rt.mic_session.take() {
        mic.stop().await;
    }
    if let Some(mut pb) = rt.playback_session.take() {
        pb.stop().await;
    }
    #[cfg(feature = "audio-io")]
    if let Some(cleanup) = rt.aec_cleanup.take() {
        cleanup();
    }
    if let Some(mut session) = rt.session.take() {
        let disconnect_timeout = if is_shutdown {
            CALL_RETRACTION_FLUSH_TIMEOUT
        } else {
            RTC_TEARDOWN_TIMEOUT
        };
        let _ = tokio::time::timeout(disconnect_timeout, session.disconnect()).await;
        // Drop the LiveKit session (releasing `LkRuntime`/`PeerConnectionFactory`) before
        // trimming the glibc arena so the large C++/Rust buffers are actually free.
        drop(session);
        if !is_shutdown {
            let _ = tokio::task::spawn_blocking(trim_allocator_after_call).await;
        }
    }
    drop(rt.signalling_sub.take());

    rt.e2ee_track_errors.clear();
    rt.e2ee_error_since.clear();
    rt.e2ee_recovery_state = None;
    shared_mixer.clear_slots();
    telemetry_agg.reset();
    let _ = (
        &rt.local_user_id,
        &rt.local_device_id,
        &rt.local_sfu_identity,
        &rt.focus,
        rt.created_ts_ms,
    );
    drop(rt);
    if !is_shutdown {
        let _ = tokio::task::spawn_blocking(trim_idle_process_memory).await;
    }
    tracing::info!(room_id = %room_id, is_shutdown, "LeaveCall teardown completed");
}

#[derive(Debug, Default)]
struct MicMeterEmitGate {
    last_emit_ms: Option<u64>,
    last_gate_open: Option<bool>,
    last_detail: bool,
}

impl MicMeterEmitGate {
    /// Returns `true` when the pump should emit `MicLevelUpdated` for this frame.
    ///
    /// With `detail_active == true`, emits at most once per `MIC_METER_THROTTLE_MS`.
    /// With `detail_active == false`, emits on the first frame and on `gate_open` transitions.
    /// Toggling `detail_active` resets tracking so the next frame emits promptly.
    fn should_emit(&mut self, ts_ms: u64, gate_open: bool, detail_active: bool) -> bool {
        if detail_active != self.last_detail {
            self.last_detail = detail_active;
            self.last_gate_open = None;
            self.last_emit_ms = None;
        }
        if detail_active {
            let due = self
                .last_emit_ms
                .is_none_or(|last| ts_ms.saturating_sub(last) >= MIC_METER_THROTTLE_MS);
            if due {
                self.last_emit_ms = Some(ts_ms);
                self.last_gate_open = Some(gate_open);
            }
            due
        } else {
            let emit = self.last_gate_open != Some(gate_open);
            if emit {
                self.last_gate_open = Some(gate_open);
                self.last_emit_ms = Some(ts_ms);
            }
            emit
        }
    }
}

#[allow(clippy::too_many_arguments)]
/// Pure snapshot helper keeping `raw` and `post_gate` levels strictly aligned per-frame and
/// per-window so closed-gate logs never pair instantaneous silence with stale open-gate peaks.
#[derive(Debug, Clone, Copy, PartialEq)]
struct MicGateStageTelemetry {
    last_raw_rms_dbfs: f32,
    last_raw_peak_dbfs: f32,
    last_post_gate_rms_dbfs: f32,
    last_post_gate_peak_dbfs: f32,
    last_gate_open: bool,
    window_raw_peak_dbfs: f32,
    window_post_gate_peak_dbfs: f32,
}

impl Default for MicGateStageTelemetry {
    fn default() -> Self {
        Self {
            last_raw_rms_dbfs: ratrix_media::SILENCE_DBFS,
            last_raw_peak_dbfs: ratrix_media::SILENCE_DBFS,
            last_post_gate_rms_dbfs: ratrix_media::SILENCE_DBFS,
            last_post_gate_peak_dbfs: ratrix_media::SILENCE_DBFS,
            last_gate_open: false,
            window_raw_peak_dbfs: ratrix_media::SILENCE_DBFS,
            window_post_gate_peak_dbfs: ratrix_media::SILENCE_DBFS,
        }
    }
}

impl MicGateStageTelemetry {
    fn record(&mut self, raw: ratrix_media::AudioLevel, gate_open: bool) {
        self.last_raw_rms_dbfs = raw.rms_dbfs;
        self.last_raw_peak_dbfs = raw.peak_dbfs;
        self.last_gate_open = gate_open;
        if raw.peak_dbfs > self.window_raw_peak_dbfs {
            self.window_raw_peak_dbfs = raw.peak_dbfs;
        }
        if gate_open {
            self.last_post_gate_rms_dbfs = raw.rms_dbfs;
            self.last_post_gate_peak_dbfs = raw.peak_dbfs;
            if raw.peak_dbfs > self.window_post_gate_peak_dbfs {
                self.window_post_gate_peak_dbfs = raw.peak_dbfs;
            }
        } else {
            self.last_post_gate_rms_dbfs = ratrix_media::SILENCE_DBFS;
            self.last_post_gate_peak_dbfs = ratrix_media::SILENCE_DBFS;
        }
    }

    fn reset_window(&mut self) {
        self.window_raw_peak_dbfs = ratrix_media::SILENCE_DBFS;
        self.window_post_gate_peak_dbfs = ratrix_media::SILENCE_DBFS;
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_mic_gate_pump(
    mic_rx: FrameReceiver<RawAudioFrame>,
    sfu_tx_slot: Arc<StdMutex<Option<FrameSender<RawAudioFrame>>>>,
    voice_gate: Arc<StdMutex<VoiceGate>>,
    mute_deafen: Arc<StdMutex<(bool, bool, bool)>>,
    evt_tx: flume::Sender<RtcEvent>,
    report_device_loss: bool,
    mic_meter_detail_active: Arc<AtomicBool>,
    mic_testing_active: Arc<AtomicBool>,
    mic_loopback_tx_slot: Arc<StdMutex<Option<FrameSender<RawAudioFrame>>>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut meter_gate = MicMeterEmitGate::default();
        let mut last_stage_log = tokio::time::Instant::now();
        let mut stage_tel = MicGateStageTelemetry::default();
        let mut smooth_gate = SmoothGateProcessor::new_48khz();
        let mut gated_buf = Vec::<f32>::with_capacity(480);
        while let Some(frame) = mic_rx.recv().await {
            let ts_ms = now_ms();
            let testing_mic = mic_testing_active.load(Ordering::Acquire);
            let (mic_muted, deafened, server_muted) = *lock_unpoisoned(&mute_deafen);
            let effective_mic_muted = mic_muted || deafened || server_muted;
            let (decision, use_pre_roll) = {
                let mut gate = lock_unpoisoned(&voice_gate);
                let decision = gate.evaluate_with_vad(
                    frame.samples(),
                    frame.vad_prob(),
                    ts_ms,
                    effective_mic_muted,
                    deafened,
                );
                let use_pre_roll = matches!(gate.mode(), VoiceInputMode::VoiceActivity { .. });
                (decision, use_pre_roll)
            };
            stage_tel.record(decision.level, decision.transmit && !testing_mic);

            let detail_active = mic_meter_detail_active.load(Ordering::Acquire) || testing_mic;
            if meter_gate.should_emit(ts_ms, decision.transmit, detail_active) {
                let _ = evt_tx.try_send(RtcEvent::MicLevelUpdated {
                    level: decision.level,
                    gate_open: decision.transmit,
                });
            }

            if testing_mic {
                if let Some(lb_tx) = lock_unpoisoned(&mic_loopback_tx_slot).clone() {
                    let _ = lb_tx.send_drop_oldest(frame.clone());
                }
            }

            if server_muted {
                // Hard server-mute gate: reset smooth fade/pre-roll state and transmit ZERO
                // microphone audio frames to LiveKit / the SFU while server-muted.
                smooth_gate.reset();
                continue;
            }

            let out_ts = smooth_gate.process_into(
                frame.samples(),
                frame.timestamp_us(),
                decision.transmit,
                use_pre_roll,
                &mut gated_buf,
            );
            let out_samples = if testing_mic {
                vec![0.0_f32; frame.samples().len()]
            } else {
                gated_buf.clone()
            };
            let out_frame = match RawAudioFrame::new_48khz(frame.channels(), out_samples, out_ts) {
                Ok(f) => f,
                Err(_) => continue,
            };

            if last_stage_log.elapsed() >= Duration::from_secs(5) {
                tracing::debug!(
                    raw_rms_dbfs = stage_tel.last_raw_rms_dbfs,
                    raw_peak_dbfs = stage_tel.last_raw_peak_dbfs,
                    post_gate_rms_dbfs = stage_tel.last_post_gate_rms_dbfs,
                    post_gate_peak_dbfs = stage_tel.last_post_gate_peak_dbfs,
                    window_raw_peak_dbfs = stage_tel.window_raw_peak_dbfs,
                    window_post_gate_peak_dbfs = stage_tel.window_post_gate_peak_dbfs,
                    gate_open = stage_tel.last_gate_open,
                    mic_muted,
                    deafened,
                    server_muted,
                    "Audio mic gate stage telemetry"
                );
                last_stage_log = tokio::time::Instant::now();
                stage_tel.reset_window();
            }

            let maybe_tx = lock_unpoisoned(&sfu_tx_slot).clone();
            if let Some(tx) = maybe_tx {
                // Transient `ChannelClosed` during republish/reconnect must not kill the capture loop.
                let _ = tx.send_drop_oldest(out_frame);
            }
        }
        if report_device_loss {
            let _ = evt_tx.try_send(RtcEvent::ErrorOccurred {
                scope: "audio_input".to_owned(),
                message: "Microphone audio device disconnected and could not be recovered. Select another input device in Settings â†’ Audio.".to_owned(),
            });
        }
    })
}

fn spawn_playback_mixer_task(
    shared_mixer: Arc<SharedMixerGains>,
    cmd_rx: flume::Receiver<MixerTrackCmd>,
    playback_tx_slot: Arc<StdMutex<Option<FrameSender<RawAudioFrame>>>>,
    evt_tx: flume::Sender<RtcEvent>,
    report_device_loss: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        struct VoiceTrackSlot {
            track_id: String,
            frames: FrameReceiver<RawAudioFrame>,
            gain_slots: Arc<ParticipantGainSlots>,
            // Always-on receiver-side ear protection (DC-blocker + TransientDeclicker +
            // EarProtectionLimiter) applied strictly to Voice tracks AFTER per-user volume gain.
            safety: ratrix_media::VoiceSafetyProcessor,
        }

        struct OwnedTrackEntry {
            voice: Option<VoiceTrackSlot>,
            stream_audio: Option<(
                String,
                FrameReceiver<RawAudioFrame>,
                Arc<ParticipantGainSlots>,
            )>,
        }

        let mut interval = tokio::time::interval(Duration::from_millis(MIXER_TICK_MS));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut mixer = AudioMixer::new();
        let mut tracks: HashMap<String, OwnedTrackEntry> = HashMap::new();
        let mut leftovers: BTreeMap<(String, AudioTrackRole), Vec<f32>> = BTreeMap::new();
        // Pre-allocated chunk pool recycled across 10 ms mixer ticks (zero per-tick heap alloc).
        let mut active_chunks: Vec<(f32, Vec<f32>)> = Vec::new();
        let mut chunk_pool: Vec<Vec<f32>> = Vec::new();
        let mut ts_us = 0u64;
        let mut last_mixer_log = tokio::time::Instant::now();
        let mut voice_peak_dbfs = ratrix_media::SILENCE_DBFS;
        let mut voice_rms_dbfs = ratrix_media::SILENCE_DBFS;
        let mut screen_peak_dbfs = ratrix_media::SILENCE_DBFS;
        let mut screen_rms_dbfs = ratrix_media::SILENCE_DBFS;
        let mut post_mix_peak_dbfs = ratrix_media::SILENCE_DBFS;
        let mut post_mix_rms_dbfs = ratrix_media::SILENCE_DBFS;

        loop {
            interval.tick().await;
            for (_, mut buf) in active_chunks.drain(..) {
                buf.clear();
                chunk_pool.push(buf);
            }

            while let Ok(cmd) = cmd_rx.try_recv() {
                match cmd {
                    MixerTrackCmd::Add {
                        participant_id,
                        track_id,
                        role,
                        frames,
                        gain_slots,
                    } => {
                        let entry = tracks.entry(participant_id).or_insert(OwnedTrackEntry {
                            voice: None,
                            stream_audio: None,
                        });
                        match role {
                            AudioTrackRole::Voice => {
                                entry.voice = Some(VoiceTrackSlot {
                                    track_id,
                                    frames,
                                    gain_slots,
                                    safety: ratrix_media::VoiceSafetyProcessor::new_48khz(
                                        AudioChannels::Stereo,
                                    ),
                                });
                            }
                            AudioTrackRole::ScreenShareAudio => {
                                entry.stream_audio = Some((track_id, frames, gain_slots))
                            }
                        }
                    }
                    MixerTrackCmd::Remove {
                        participant_id,
                        track_id,
                        role,
                    } => {
                        if let Some(entry) = tracks.get_mut(&participant_id) {
                            match role {
                                AudioTrackRole::Voice => {
                                    if entry
                                        .voice
                                        .as_ref()
                                        .is_some_and(|slot| slot.track_id == track_id)
                                    {
                                        entry.voice = None;
                                    }
                                }
                                AudioTrackRole::ScreenShareAudio => {
                                    if entry
                                        .stream_audio
                                        .as_ref()
                                        .is_some_and(|(id, _, _)| id == &track_id)
                                    {
                                        entry.stream_audio = None;
                                    }
                                }
                            }
                        }
                        leftovers.remove(&(participant_id, role));
                    }
                    MixerTrackCmd::RemoveParticipant(participant_id) => {
                        tracks.remove(&participant_id);
                        leftovers.remove(&(participant_id.clone(), AudioTrackRole::Voice));
                        leftovers.remove(&(participant_id, AudioTrackRole::ScreenShareAudio));
                    }
                }
            }

            let deafened = shared_mixer.is_deafened();

            for (pid, entry) in &mut tracks {
                // 1. Remote Voice stream: apply per-user 0.0..=2.0 gain FIRST, then always-on
                //    VoiceSafetyProcessor so 200% boost still cannot exceed -3 dBFS peak / -10 dBFS RMS.
                if let Some(slot) = entry.voice.as_mut() {
                    let gain = if deafened {
                        0.0
                    } else {
                        slot.gain_slots.load(AudioTrackRole::Voice)
                    };
                    if gain <= 0.0 {
                        while slot.frames.try_recv().is_ok() {}
                        if let Some(buf) = leftovers.get_mut(&(pid.clone(), AudioTrackRole::Voice))
                        {
                            buf.clear();
                        }
                        slot.safety.reset();
                    } else {
                        let buf = leftovers
                            .entry((pid.clone(), AudioTrackRole::Voice))
                            .or_default();
                        while let Ok(frame) = slot.frames.try_recv() {
                            if frame.channels() == AudioChannels::Stereo {
                                buf.extend_from_slice(frame.samples());
                            } else {
                                for &s in frame.samples() {
                                    buf.push(s);
                                    buf.push(s);
                                }
                            }
                        }
                        if buf.len() > MAX_MIXER_LEFTOVER_STEREO_SAMPLES {
                            let excess = ((buf.len() - MAX_MIXER_LEFTOVER_STEREO_SAMPLES) / 2) * 2;
                            buf.drain(..excess);
                        }
                        if buf.len() >= STEREO_10MS_SAMPLES {
                            let mut chunk = chunk_pool
                                .pop()
                                .unwrap_or_else(|| Vec::with_capacity(STEREO_10MS_SAMPLES));
                            chunk.clear();
                            chunk.extend_from_slice(&buf[..STEREO_10MS_SAMPLES]);
                            buf.drain(..STEREO_10MS_SAMPLES);

                            let clean_gain = crate::mixer::sanitize_participant_gain(gain);
                            for s in &mut chunk {
                                *s = if s.is_finite() { *s * clean_gain } else { 0.0 };
                            }
                            slot.safety.process_in_place(&mut chunk);

                            let lvl = ratrix_media::compute_audio_level(&chunk);
                            if lvl.peak_dbfs >= voice_peak_dbfs {
                                voice_peak_dbfs = lvl.peak_dbfs;
                                voice_rms_dbfs = lvl.rms_dbfs;
                            }
                            // Gain was already applied prior to VoiceSafetyProcessor.
                            active_chunks.push((1.0_f32, chunk));
                        }
                    }
                }

                // 2. Remote ScreenShareAudio stream: full-range and transparent (NO voice RMS limiter or HPF).
                if let Some((_, rx, gain_slots)) = entry.stream_audio.as_ref() {
                    let gain = gain_slots.load(AudioTrackRole::ScreenShareAudio);
                    if gain <= 0.0 {
                        while rx.try_recv().is_ok() {}
                        if let Some(buf) =
                            leftovers.get_mut(&(pid.clone(), AudioTrackRole::ScreenShareAudio))
                        {
                            buf.clear();
                        }
                    } else {
                        let buf = leftovers
                            .entry((pid.clone(), AudioTrackRole::ScreenShareAudio))
                            .or_default();
                        while let Ok(frame) = rx.try_recv() {
                            if frame.channels() == AudioChannels::Stereo {
                                buf.extend_from_slice(frame.samples());
                            } else {
                                for &s in frame.samples() {
                                    buf.push(s);
                                    buf.push(s);
                                }
                            }
                        }
                        if buf.len() > MAX_MIXER_LEFTOVER_STEREO_SAMPLES {
                            let excess = ((buf.len() - MAX_MIXER_LEFTOVER_STEREO_SAMPLES) / 2) * 2;
                            buf.drain(..excess);
                        }
                        if buf.len() >= STEREO_10MS_SAMPLES {
                            let mut chunk = chunk_pool
                                .pop()
                                .unwrap_or_else(|| Vec::with_capacity(STEREO_10MS_SAMPLES));
                            chunk.clear();
                            chunk.extend_from_slice(&buf[..STEREO_10MS_SAMPLES]);
                            buf.drain(..STEREO_10MS_SAMPLES);

                            let lvl = ratrix_media::compute_audio_level(&chunk);
                            if lvl.peak_dbfs >= screen_peak_dbfs {
                                screen_peak_dbfs = lvl.peak_dbfs;
                                screen_rms_dbfs = lvl.rms_dbfs;
                            }
                            active_chunks.push((gain, chunk));
                        }
                    }
                }
            }

            let inputs: Vec<MixerGainInput<'_>> = active_chunks
                .iter()
                .map(|(gain, samples)| MixerGainInput {
                    gain: *gain,
                    samples: samples.as_slice(),
                })
                .collect();

            // Deafen is already applied per-role above so ScreenShareAudio stays audible.
            let mixed = mixer.mix_gains_into(STEREO_10MS_SAMPLES, false, inputs);
            let mix_lvl = ratrix_media::compute_audio_level(mixed);
            if mix_lvl.peak_dbfs >= post_mix_peak_dbfs {
                post_mix_peak_dbfs = mix_lvl.peak_dbfs;
                post_mix_rms_dbfs = mix_lvl.rms_dbfs;
            }
            if last_mixer_log.elapsed() >= Duration::from_secs(5) {
                let voice_tracks = tracks.values().filter(|e| e.voice.is_some()).count();
                let screenshare_tracks =
                    tracks.values().filter(|e| e.stream_audio.is_some()).count();
                tracing::debug!(
                    inbound_voice_rms_dbfs = voice_rms_dbfs,
                    inbound_voice_peak_dbfs = voice_peak_dbfs,
                    inbound_screen_rms_dbfs = screen_rms_dbfs,
                    inbound_screen_peak_dbfs = screen_peak_dbfs,
                    post_mix_rms_dbfs,
                    post_mix_peak_dbfs,
                    deafened,
                    participants = tracks.len(),
                    voice_tracks,
                    screenshare_tracks,
                    "Audio mixer stage telemetry"
                );
                last_mixer_log = tokio::time::Instant::now();
                voice_peak_dbfs = ratrix_media::SILENCE_DBFS;
                voice_rms_dbfs = ratrix_media::SILENCE_DBFS;
                screen_peak_dbfs = ratrix_media::SILENCE_DBFS;
                screen_rms_dbfs = ratrix_media::SILENCE_DBFS;
                post_mix_peak_dbfs = ratrix_media::SILENCE_DBFS;
                post_mix_rms_dbfs = ratrix_media::SILENCE_DBFS;
            }
            let maybe_playback_tx = lock_unpoisoned(&playback_tx_slot).clone();
            if let Some(playback_tx) = maybe_playback_tx {
                if let Ok(frame) =
                    RawAudioFrame::new_48khz(AudioChannels::Stereo, mixed.to_vec(), ts_us)
                {
                    ts_us = ts_us.saturating_add(10_000);
                    if playback_tx.send_drop_oldest(frame).is_err() {
                        *lock_unpoisoned(&playback_tx_slot) = None;
                        if report_device_loss {
                            let _ = evt_tx.try_send(RtcEvent::ErrorOccurred {
                                scope: "audio_output".to_owned(),
                                message: "Audio output device disconnected and could not be recovered. Select another output device in Settings â†’ Audio.".to_owned(),
                            });
                        }
                    }
                }
            }
        }
    })
}

fn sync_mixer_gains(state: &RtcState, shared_mixer: &Arc<SharedMixerGains>) {
    shared_mixer.sync_from_state(state);
}

fn resolve_peer_ids(participant_id: &str, members: &[CallMemberRecord]) -> (String, String) {
    if let Some((u, d)) = parse_sfu_identity(participant_id) {
        return (u, d);
    }
    if let Some(m) = members.iter().find(|m| m.user_id == participant_id) {
        return (m.user_id.clone(), m.device_id.clone());
    }
    (participant_id.to_owned(), String::new())
}

async fn sync_ptt_session<P: GlobalPttBackend>(
    mode: VoiceInputMode,
    backend: &Option<Arc<P>>,
    shortcut: &PttShortcutSpec,
    ptt_session: &mut Option<GlobalPttSession>,
) {
    if matches!(mode, VoiceInputMode::PushToTalk { .. }) {
        if ptt_session.is_none() {
            if let Some(b) = backend {
                match b.start(shortcut.clone()).await {
                    Ok(sess) => *ptt_session = Some(sess),
                    Err(err) => tracing::warn!(?err, "Failed starting GlobalPttBackend session"),
                }
            }
        }
    } else {
        stop_ptt(ptt_session).await;
    }
}

async fn stop_ptt(ptt_session: &mut Option<GlobalPttSession>) {
    if let Some(mut sess) = ptt_session.take() {
        let _ = sess.stop().await;
    }
}

async fn emit_state_and_errors(
    evt_tx: &flume::Sender<RtcEvent>,
    state: &RtcState,
    state_changed: bool,
    edge_events: &[(String, String)],
) -> bool {
    if state_changed
        && evt_tx
            .send_async(RtcEvent::StateChanged(Arc::new(state.clone())))
            .await
            .is_err()
    {
        return false;
    }
    for (scope, message) in edge_events {
        if evt_tx
            .send_async(RtcEvent::ErrorOccurred {
                scope: scope.clone(),
                message: message.clone(),
            })
            .await
            .is_err()
        {
            return false;
        }
    }
    true
}

async fn recv_opt_flume<T>(rx: Option<&flume::Receiver<T>>) -> Option<T> {
    match rx {
        Some(r) => match r.recv_async().await {
            Ok(val) => Some(val),
            Err(_) => std::future::pending().await,
        },
        None => std::future::pending().await,
    }
}

async fn next_opt_interval(interval: &mut Option<tokio::time::Interval>) {
    match interval.as_mut() {
        Some(iv) => {
            iv.tick().await;
        }
        None => std::future::pending().await,
    }
}

#[inline]
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use ratrix_media::{
        frame_channel, software_fallback_encoder, HardwareCapabilities, StaticHardwareProbe,
    };

    use super::*;
    use crate::{
        encoder::ScreenshareConfig,
        protocol::{create_rtc_bridge, RtcCommand},
        signalling::{EncryptionKeysPayload, OpenIdTokenPayload, SfuTokenResponse},
        state::CallConnectionState,
        telemetry::RawTransportStats,
    };

    type SentKeyLog = Vec<(String, Vec<(String, String)>, u8)>;

    #[test]
    fn mic_meter_gate_detail_off_emits_first_frame_and_gate_flips_only() {
        let mut gate = MicMeterEmitGate::default();
        assert!(gate.should_emit(0, false, false), "first frame emits");
        assert!(
            !gate.should_emit(10, false, false),
            "steady closed suppressed"
        );
        assert!(
            !gate.should_emit(100, false, false),
            "still steady suppressed"
        );
        assert!(gate.should_emit(110, true, false), "open edge emits");
        assert!(
            !gate.should_emit(120, true, false),
            "steady open suppressed"
        );
        assert!(!gate.should_emit(500, true, false), "no periodic emission");
        assert!(gate.should_emit(510, false, false), "close edge emits");
        assert!(
            !gate.should_emit(520, false, false),
            "steady closed suppressed again"
        );
    }

    #[test]
    fn mic_meter_gate_detail_on_emits_every_throttle_window() {
        let mut gate = MicMeterEmitGate::default();
        assert!(gate.should_emit(0, false, true));
        assert!(!gate.should_emit(25, false, true));
        assert!(!gate.should_emit(49, false, true));
        assert!(gate.should_emit(50, false, true));
        assert!(!gate.should_emit(99, false, true));
        assert!(gate.should_emit(100, true, true));
        assert!(!gate.should_emit(149, true, true));
        assert!(gate.should_emit(150, true, true));
    }

    #[test]
    fn mic_meter_gate_false_to_true_emits_promptly_on_next_frame() {
        let mut gate = MicMeterEmitGate::default();
        assert!(gate.should_emit(0, false, false));
        assert!(!gate.should_emit(10, false, false));
        // Toggle detail on: must emit on the very next frame, not wait for throttle boundary.
        assert!(gate.should_emit(15, false, true));
        assert!(!gate.should_emit(20, false, true));
        assert!(gate.should_emit(65, false, true));
        // Toggle back off: reset tracking and emit on next frame, then edge-only.
        assert!(gate.should_emit(70, false, false));
        assert!(!gate.should_emit(80, false, false));
        assert!(gate.should_emit(90, true, false));
    }

    #[derive(Clone, Default)]
    struct MockSignalling {
        user_id: String,
        device_id: String,
        initial_members: Arc<StdMutex<Vec<CallMemberRecord>>>,
        sub_tx: Arc<StdMutex<Option<flume::Sender<SignallingEvent>>>>,
        sent_keys: Arc<StdMutex<SentKeyLog>>,
        sent_payloads: Arc<StdMutex<Vec<EncryptionKeysPayload>>>,
        published: Arc<AtomicUsize>,
        cleared: Arc<AtomicUsize>,
    }

    impl MatrixRtcSignalling for MockSignalling {
        async fn local_identity(&self) -> Result<(String, String), RtcError> {
            Ok((self.user_id.clone(), self.device_id.clone()))
        }
        async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
            Ok(vec![LivekitFocusSpec {
                alias: "!r:localhost:8008".to_owned(),
                service_url: "http://localhost:8080".to_owned(),
            }])
        }
        async fn fetch_room_members(
            &self,
            _room_id: &str,
        ) -> Result<Vec<CallMemberRecord>, RtcError> {
            Ok(self.initial_members.lock().unwrap().clone())
        }
        async fn publish_membership(
            &self,
            _room_id: &str,
            _foci_preferred: Vec<LivekitFocusSpec>,
            _created_ts_ms: Option<u64>,
            _expires_ms: u64,
        ) -> Result<(), RtcError> {
            self.published.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn clear_membership(&self, _room_id: &str) -> Result<(), RtcError> {
            self.cleared.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
        async fn schedule_delayed_leave(
            &self,
            _room_id: &str,
            _delay_ms: u64,
        ) -> Result<Option<String>, RtcError> {
            Ok(Some("del-1".to_owned()))
        }
        async fn restart_delayed_leave(&self, _delay_id: &str) -> Result<(), RtcError> {
            Ok(())
        }
        async fn cancel_delayed_leave(&self, _delay_id: &str) -> Result<(), RtcError> {
            Ok(())
        }
        async fn request_openid_token(&self) -> Result<OpenIdTokenPayload, RtcError> {
            Ok(OpenIdTokenPayload {
                access_token: "tok".to_owned(),
                token_type: "Bearer".to_owned(),
                matrix_server_name: "localhost:8008".to_owned(),
                expires_in: 3600,
            })
        }
        async fn send_encrypted_call_keys(
            &self,
            room_id: &str,
            recipients: &[(String, String)],
            payload: &crate::signalling::EncryptionKeysPayload,
        ) -> Result<Vec<(String, String)>, RtcError> {
            let idx = payload.keys.first().map(|k| k.index).unwrap_or(0);
            self.sent_keys
                .lock()
                .unwrap()
                .push((room_id.to_owned(), recipients.to_vec(), idx));
            self.sent_payloads.lock().unwrap().push(payload.clone());
            Ok(vec![])
        }
        async fn subscribe_signalling_events(
            &self,
            _room_id: &str,
        ) -> Result<SignallingSubscription, RtcError> {
            let (tx, rx) = flume::bounded(32);
            *self.sub_tx.lock().unwrap() = Some(tx);
            Ok(SignallingSubscription::new(rx, None))
        }
    }

    #[derive(Clone, Default)]
    struct MockJwt;
    impl SfuJwtExchanger for MockJwt {
        async fn exchange_openid_for_jwt(
            &self,
            _service_url: &str,
            request: &SfuTokenRequest,
        ) -> Result<SfuTokenResponse, RtcError> {
            Ok(SfuTokenResponse {
                url: "ws://localhost:7880".to_owned(),
                jwt: format!("hdr.{}.sig", request.member.id),
            })
        }
    }

    #[derive(Clone, Default)]
    struct MockTransport {
        installed_keys: Arc<StdMutex<Vec<(String, u8)>>>,
        evt_tx: Arc<StdMutex<Option<flume::Sender<TransportEvent>>>>,
        screenshare_published: Arc<AtomicBool>,
        disconnected: Arc<AtomicBool>,
    }

    struct MockSession {
        local_id: String,
        installed_keys: Arc<StdMutex<Vec<(String, u8)>>>,
        screenshare_published: Arc<AtomicBool>,
        disconnected: Arc<AtomicBool>,
    }

    impl RtcTransportSession for MockSession {
        fn local_identity(&self) -> &str {
            &self.local_id
        }
        fn is_e2ee_enabled(&self) -> bool {
            true
        }
        fn is_data_encryption_enabled(&self) -> bool {
            true
        }
        fn set_participant_key<'a>(
            &'a self,
            participant_identity: &'a str,
            key_index: u8,
            _key: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
            Box::pin(async move {
                self.installed_keys
                    .lock()
                    .unwrap()
                    .push((participant_identity.to_owned(), key_index));
                Ok(())
            })
        }
        fn ratchet_local_key<'a>(
            &'a self,
            key_index: u8,
            _new_key: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
            Box::pin(async move {
                self.installed_keys
                    .lock()
                    .unwrap()
                    .push((self.local_id.clone(), key_index));
                Ok(())
            })
        }
        fn publish_microphone(
            &mut self,
            _profile: VoiceProfile,
        ) -> Pin<Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>>
        {
            Box::pin(async {
                let (tx, rx) = frame_channel(8);
                tokio::spawn(async move { while rx.recv().await.is_some() {} });
                Ok(tx)
            })
        }
        fn set_microphone_muted(
            &mut self,
            _muted: bool,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_microphone(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn publish_screenshare_video(
            &mut self,
            _spec: ScreenshareVideoPublishSpec,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async {
                self.screenshare_published.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
        fn unpublish_screenshare_video(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async {
                self.screenshare_published.store(false, Ordering::SeqCst);
                Ok(())
            })
        }
        fn publish_screenshare_audio(
            &mut self,
            _spec: ScreenshareAudioPublishSpec,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_screenshare_audio(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn collect_stats(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
        {
            Box::pin(async {
                Ok(RawTransportStats {
                    timestamp_ms: now_ms(),
                    rtt_ms: Some(9),
                    ..Default::default()
                })
            })
        }
        fn send_encrypted_data(
            &self,
            _topic: String,
            _payload: Vec<u8>,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn disconnect(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async {
                self.disconnected.store(true, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    impl RtcTransport for MockTransport {
        async fn connect(
            &self,
            req: ConnectRequest,
        ) -> Result<
            (
                Box<dyn RtcTransportSession>,
                flume::Receiver<TransportEvent>,
            ),
            RtcError,
        > {
            let (tx, rx) = flume::bounded(32);
            *self.evt_tx.lock().unwrap() = Some(tx);
            Ok((
                Box::new(MockSession {
                    local_id: req.local_sfu_identity.clone(),
                    installed_keys: Arc::clone(&self.installed_keys),
                    screenshare_published: Arc::clone(&self.screenshare_published),
                    disconnected: Arc::clone(&self.disconnected),
                }),
                rx,
            ))
        }
    }

    #[tokio::test]
    async fn actor_handles_join_pre_connect_keys_screenshare_and_clean_teardown() {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let jwt = Arc::new(MockJwt);
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(crate::traits::NullAudioDevice);
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let (_vtx, vrx) = frame_channel(3);
        let (_atx, arx) = frame_channel(16);
        let share_provider = Arc::new(ChannelScreenshareProvider::new(vrx, Some(arx)));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            jwt,
            Arc::clone(&tr),
            audio,
            probe,
            RtcActorOptions::with_screenshare(share_provider),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });

        // Wait for Connected state.
        let mut connected = false;
        for _ in 0..20 {
            if let Ok(RtcEvent::StateChanged(st)) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if st.connection == CallConnectionState::Connected {
                    connected = true;
                    break;
                }
            }
        }
        assert!(connected);

        // Guard 1: Bob is an active MSC4143 member, and his encrypted key arrives BEFORE
        // Bob's LiveKit `ParticipantConnected` event fires.
        let bob_key_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0x55u8; 32]);
        let sig_sub_tx = sig.sub_tx.lock().unwrap().clone().unwrap();
        sig_sub_tx
            .send_async(SignallingEvent::MembersSnapshot {
                room_id: "!r:localhost:8008".to_owned(),
                members: vec![CallMemberRecord {
                    user_id: "@bob:localhost:8008".to_owned(),
                    device_id: "BDEV".to_owned(),
                    state_key: "_@bob:localhost:8008_BDEV_m.call".to_owned(),
                    created_ts_ms: now_ms(),
                    expires_ms: 60_000,
                    foci_preferred: vec![],
                }],
            })
            .await
            .unwrap();
        sig_sub_tx
            .send_async(SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@bob:localhost:8008".to_owned(),
                payload: crate::signalling::EncryptionKeysPayload {
                    room_id: Some("!r:localhost:8008".to_owned()),
                    call_id: String::new(),
                    device_id: "BDEV".to_owned(),
                    sent_ts: Some(1),
                    keys: vec![crate::signalling::EncodedMediaKey {
                        index: 0,
                        key: bob_key_b64,
                    }],
                },
            })
            .await
            .unwrap();

        let tr_evt_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        tr_evt_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig::default()));

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(tr.screenshare_published.load(Ordering::SeqCst));
        assert!(tr
            .installed_keys
            .lock()
            .unwrap()
            .iter()
            .any(|(id, idx)| id == "@bob:localhost:8008:BDEV" && *idx == 0));

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert!(tr.disconnected.load(Ordering::SeqCst));
        assert_eq!(sig.cleared.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn actor_rejects_unencrypted_soundboard_and_enforces_e2ee_and_mute() {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let jwt = Arc::new(MockJwt);
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(crate::traits::NullAudioDevice);
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            jwt,
            Arc::clone(&tr),
            audio,
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        for _ in 0..20 {
            if let Ok(RtcEvent::StateChanged(st)) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if st.connection == CallConnectionState::Connected {
                    break;
                }
            }
        }

        let tr_evt_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        let valid_json =
            br#"{"url":"mxc://localhost:8008/airhorn","shortcode":"airhorn"}"#.to_vec();

        async fn next_non_telemetry_event(evt_rx: &flume::Receiver<RtcEvent>) -> RtcEvent {
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    let ev = evt_rx.recv_async().await.unwrap();
                    if !matches!(ev, RtcEvent::TelemetryTick(_)) {
                        break ev;
                    }
                }
            })
            .await
            .unwrap()
        }

        // 1. Unencrypted packet inside encrypted call -> MUST be rejected & never played.
        tr_evt_tx
            .send_async(TransportEvent::DataPacketReceived {
                participant_id: Some("@eve:localhost:8008:EDEV".to_owned()),
                topic: Some(SOUNDBOARD_DATA_TOPIC.to_owned()),
                payload: valid_json.clone(),
                reliable: true,
                was_encrypted: false,
            })
            .await
            .unwrap();

        let ev1 = next_non_telemetry_event(&bridge.evt_rx).await;
        assert!(matches!(
            ev1,
            RtcEvent::SoundboardPacketRejected { ref reason, .. } if reason == "unencrypted_in_encrypted_call"
        ));

        // 2. Encrypted packet -> accepted & emitted as SoundboardPlayReceived.
        tr_evt_tx
            .send_async(TransportEvent::DataPacketReceived {
                participant_id: Some("@bob:localhost:8008:BDEV".to_owned()),
                topic: Some(SOUNDBOARD_DATA_TOPIC.to_owned()),
                payload: valid_json.clone(),
                reliable: true,
                was_encrypted: true,
            })
            .await
            .unwrap();

        let ev2 = next_non_telemetry_event(&bridge.evt_rx).await;
        assert!(matches!(
            ev2,
            RtcEvent::SoundboardPlayReceived {
                ref sender_user_id,
                ref shortcode,
                is_local: false,
                ..
            } if sender_user_id == "@bob:localhost:8008" && shortcode == "airhorn"
        ));

        // 3. Muting @bob suppresses subsequent encrypted packets from @bob.
        bridge.send(RtcCommand::SetParticipantSoundboardMuted {
            user_id: "@bob:localhost:8008".to_owned(),
            muted: true,
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.soundboard_muted_users.contains("@bob:localhost:8008") {
                        break;
                    }
                }
            }
        })
        .await
        .expect("mute state update");

        tr_evt_tx
            .send_async(TransportEvent::DataPacketReceived {
                participant_id: Some("@bob:localhost:8008:BDEV".to_owned()),
                topic: Some(SOUNDBOARD_DATA_TOPIC.to_owned()),
                payload: valid_json,
                reliable: true,
                was_encrypted: true,
            })
            .await
            .unwrap();

        let ev3 = next_non_telemetry_event(&bridge.evt_rx).await;
        assert!(matches!(
            ev3,
            RtcEvent::SoundboardPacketRejected { ref reason, .. } if reason == "sender_muted"
        ));

        // 4. Local PlaySoundboardClip emits local SoundboardPlayReceived.
        bridge.send(RtcCommand::PlaySoundboardClip {
            url: "mxc://localhost:8008/ding".to_owned(),
            shortcode: "ding".to_owned(),
        });
        let ev4 = next_non_telemetry_event(&bridge.evt_rx).await;
        assert!(matches!(
            ev4,
            RtcEvent::SoundboardPlayReceived {
                ref shortcode,
                is_local: true,
                ..
            } if shortcode == "ding"
        ));

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn join_call_falls_back_to_room_foci_preferred_when_discovery_empty() {
        #[derive(Clone)]
        struct RoomFallbackSignalling {
            room_members: Vec<CallMemberRecord>,
            sub_tx: Arc<StdMutex<Option<flume::Sender<SignallingEvent>>>>,
        }

        impl MatrixRtcSignalling for RoomFallbackSignalling {
            async fn local_identity(&self) -> Result<(String, String), RtcError> {
                Ok(("@alice:matrix.org".to_owned(), "ADEV".to_owned()))
            }
            async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
                Err(RtcError::Signalling(
                    "homeserver advertised no MSC4143 LiveKit RTC focus".to_owned(),
                ))
            }
            async fn fetch_room_members(
                &self,
                _room_id: &str,
            ) -> Result<Vec<CallMemberRecord>, RtcError> {
                Ok(self.room_members.clone())
            }
            async fn publish_membership(
                &self,
                _room_id: &str,
                _foci_preferred: Vec<LivekitFocusSpec>,
                _created_ts_ms: Option<u64>,
                _expires_ms: u64,
            ) -> Result<(), RtcError> {
                Ok(())
            }
            async fn clear_membership(&self, _room_id: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn schedule_delayed_leave(
                &self,
                _room_id: &str,
                _delay_ms: u64,
            ) -> Result<Option<String>, RtcError> {
                Ok(None)
            }
            async fn restart_delayed_leave(&self, _delay_id: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn cancel_delayed_leave(&self, _delay_id: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn request_openid_token(&self) -> Result<OpenIdTokenPayload, RtcError> {
                Ok(OpenIdTokenPayload {
                    access_token: "tok".to_owned(),
                    token_type: "Bearer".to_owned(),
                    matrix_server_name: "matrix.org".to_owned(),
                    expires_in: 3600,
                })
            }
            async fn send_encrypted_call_keys(
                &self,
                _room_id: &str,
                _recipients: &[(String, String)],
                _payload: &EncryptionKeysPayload,
            ) -> Result<Vec<(String, String)>, RtcError> {
                Ok(vec![])
            }
            async fn subscribe_signalling_events(
                &self,
                _room_id: &str,
            ) -> Result<SignallingSubscription, RtcError> {
                let (tx, rx) = flume::bounded(8);
                *self.sub_tx.lock().unwrap() = Some(tx);
                Ok(SignallingSubscription::new(rx, None))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(RoomFallbackSignalling {
            room_members: vec![CallMemberRecord {
                user_id: "@bob:example.org".to_owned(),
                device_id: "BDEV".to_owned(),
                state_key: "_@bob:example.org_BDEV_m.call".to_owned(),
                created_ts_ms: now_ms().saturating_sub(1_000),
                expires_ms: 60_000,
                foci_preferred: vec![LivekitFocusSpec {
                    alias: "!voice:matrix.org".to_owned(),
                    service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
                }],
            }],
            sub_tx: Arc::new(StdMutex::new(None)),
        });
        let jwt = Arc::new(MockJwt);
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(crate::traits::NullAudioDevice);
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            jwt,
            Arc::clone(&tr),
            audio,
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!voice:matrix.org".to_owned(),
        });

        let mut connected_state = None;
        for _ in 0..20 {
            if let Ok(RtcEvent::StateChanged(st)) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if st.connection == CallConnectionState::Connected {
                    connected_state = Some(st);
                    break;
                }
            }
        }
        let st = connected_state.expect("join_call should connect via room foci_preferred");
        assert_eq!(
            st.active_focus.as_ref().map(|f| f.service_url.as_str()),
            Some("https://livekit-jwt.call.matrix.org")
        );

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn join_call_fails_cleanly_when_call_member_publish_errors() {
        #[derive(Clone)]
        struct FailingPublishSignalling {
            sub_tx: Arc<StdMutex<Option<flume::Sender<SignallingEvent>>>>,
        }

        impl MatrixRtcSignalling for FailingPublishSignalling {
            async fn local_identity(&self) -> Result<(String, String), RtcError> {
                Ok(("@alice:matrix.org".to_owned(), "ADEV".to_owned()))
            }
            async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
                Ok(vec![LivekitFocusSpec {
                    alias: String::new(),
                    service_url: "https://livekit-jwt.call.matrix.org".to_owned(),
                }])
            }
            async fn fetch_room_members(
                &self,
                _room_id: &str,
            ) -> Result<Vec<CallMemberRecord>, RtcError> {
                Ok(vec![])
            }
            async fn publish_membership(
                &self,
                _room_id: &str,
                _foci_preferred: Vec<LivekitFocusSpec>,
                _created_ts_ms: Option<u64>,
                _expires_ms: u64,
            ) -> Result<(), RtcError> {
                Err(RtcError::Signalling(
                    "send call.member failed: M_FORBIDDEN (insufficient power level)".to_owned(),
                ))
            }
            async fn clear_membership(&self, _room_id: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn schedule_delayed_leave(
                &self,
                _room_id: &str,
                _delay_ms: u64,
            ) -> Result<Option<String>, RtcError> {
                Ok(None)
            }
            async fn restart_delayed_leave(&self, _delay_id: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn cancel_delayed_leave(&self, _delay_id: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn request_openid_token(&self) -> Result<OpenIdTokenPayload, RtcError> {
                Ok(OpenIdTokenPayload {
                    access_token: "tok".to_owned(),
                    token_type: "Bearer".to_owned(),
                    matrix_server_name: "matrix.org".to_owned(),
                    expires_in: 3600,
                })
            }
            async fn send_encrypted_call_keys(
                &self,
                _room_id: &str,
                _recipients: &[(String, String)],
                _payload: &EncryptionKeysPayload,
            ) -> Result<Vec<(String, String)>, RtcError> {
                Ok(vec![])
            }
            async fn subscribe_signalling_events(
                &self,
                _room_id: &str,
            ) -> Result<SignallingSubscription, RtcError> {
                let (tx, rx) = flume::bounded(8);
                *self.sub_tx.lock().unwrap() = Some(tx);
                Ok(SignallingSubscription::new(rx, None))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(FailingPublishSignalling {
            sub_tx: Arc::new(StdMutex::new(None)),
        });
        let jwt = Arc::new(MockJwt);
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(crate::traits::NullAudioDevice);
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            jwt,
            tr,
            audio,
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!voice:matrix.org".to_owned(),
        });

        let mut error_msg = None;
        for _ in 0..10 {
            if let Ok(RtcEvent::ErrorOccurred { scope, message }) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if scope == "join_call" {
                    error_msg = Some(message);
                    break;
                }
            }
        }
        let msg =
            error_msg.expect("join_call must emit ErrorOccurred on publish_membership failure");
        assert!(
            msg.contains("send call.member failed"),
            "unexpected error: {msg}"
        );

        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_coupled_deafen_syncs_transport_mixer_and_playback_sink() {
        use crate::traits::{
            AudioDeviceStopper, LocalAudioDevice, LocalMicSession, LocalPlaybackSession,
        };
        use ratrix_media::frame_channel;
        use std::sync::atomic::AtomicBool;

        struct SyncCheckAudioDevice {
            playback_muted: Arc<StdMutex<Option<Arc<AtomicBool>>>>,
        }
        struct DummyStopper;
        impl AudioDeviceStopper for DummyStopper {
            fn signal_stop(&self) {}
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
        }
        impl LocalAudioDevice for SyncCheckAudioDevice {
            async fn start_mic_capture(
                &self,
                _channels: AudioChannels,
            ) -> Result<LocalMicSession, RtcError> {
                let (_tx, rx) = frame_channel(4);
                Ok(LocalMicSession::new(rx, Box::new(DummyStopper)))
            }
            async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
                let (tx, _rx) = frame_channel(4);
                let flag = Arc::new(AtomicBool::new(false));
                *lock_unpoisoned(&self.playback_muted) = Some(Arc::clone(&flag));
                Ok(LocalPlaybackSession::with_output_mute_flag(
                    tx,
                    Box::new(DummyStopper),
                    flag,
                ))
            }
        }

        struct MuteTrackingTransport {
            mic_muted: Arc<AtomicBool>,
        }
        struct MuteTrackingSession(Arc<AtomicBool>);
        impl RtcTransportSession for MuteTrackingSession {
            fn local_identity(&self) -> &str {
                "@alice:localhost:8008:ADEV"
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, rx) = frame_channel(4);
                    tokio::spawn(async move { while rx.recv().await.is_some() {} });
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                muted: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                let flag = Arc::clone(&self.0);
                Box::pin(async move {
                    flag.store(muted, Ordering::SeqCst);
                    Ok(())
                })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }
        impl RtcTransport for MuteTrackingTransport {
            async fn connect(
                &self,
                _: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (_tx, rx) = flume::bounded(8);
                Ok((
                    Box::new(MuteTrackingSession(Arc::clone(&self.mic_muted))),
                    rx,
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let playback_muted_slot = Arc::new(StdMutex::new(None));
        let audio = Arc::new(SyncCheckAudioDevice {
            playback_muted: Arc::clone(&playback_muted_slot),
        });
        let mic_muted_flag = Arc::new(AtomicBool::new(false));
        let tr = Arc::new(MuteTrackingTransport {
            mic_muted: Arc::clone(&mic_muted_flag),
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            tr,
            audio,
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        // Pre-deafen before joining -> must sync on start_call.
        bridge.send(RtcCommand::SetDeafened(true));
        bridge.send(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });

        let wait_state = |pred: fn(&RtcState) -> bool| {
            let rx = bridge.evt_rx.clone();
            async move {
                tokio::time::timeout(Duration::from_secs(2), async {
                    while let Ok(ev) = rx.recv_async().await {
                        if let RtcEvent::StateChanged(st) = ev {
                            if pred(&st) {
                                return st;
                            }
                        }
                    }
                    panic!("event channel closed unexpectedly");
                })
                .await
                .unwrap()
            }
        };

        let st_conn = wait_state(|s| s.connection == CallConnectionState::Connected).await;
        assert!(st_conn.deafened);
        assert!(st_conn.mic_muted);
        assert!(mic_muted_flag.load(Ordering::SeqCst));
        let pb_flag = lock_unpoisoned(&playback_muted_slot).clone().unwrap();
        // Playback sink stays unmuted so ScreenShareAudio remains audible while deafened.
        assert!(!pb_flag.load(Ordering::SeqCst));

        // Manual mic unmute disables deafen and unmutes transport mic while playback stays live.
        bridge.send(RtcCommand::SetMicMuted(false));
        let st_unmute = wait_state(|s| !s.deafened && !s.mic_muted).await;
        assert!(!st_unmute.deafened);
        assert!(!st_unmute.mic_muted);
        assert!(!mic_muted_flag.load(Ordering::SeqCst));
        assert!(!pb_flag.load(Ordering::SeqCst));

        // Deafen again then undeafen -> mic mutes/restores; playback sink remains unmuted.
        bridge.send(RtcCommand::SetDeafened(true));
        let _ = wait_state(|s| s.deafened && s.mic_muted).await;
        assert!(mic_muted_flag.load(Ordering::SeqCst));
        assert!(!pb_flag.load(Ordering::SeqCst));

        bridge.send(RtcCommand::SetDeafened(false));
        let _ = wait_state(|s| !s.deafened && !s.mic_muted).await;
        assert!(!mic_muted_flag.load(Ordering::SeqCst));
        assert!(!pb_flag.load(Ordering::SeqCst));

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn ptt_cannot_transmit_microphone_audio_while_deafened() {
        use crate::traits::{
            AudioDeviceStopper, LocalAudioDevice, LocalMicSession, LocalPlaybackSession,
        };
        use ratrix_media::frame_channel;
        use std::sync::atomic::AtomicBool;

        struct DummyStopper;
        impl AudioDeviceStopper for DummyStopper {
            fn signal_stop(&self) {}
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
        }
        struct LockedMicDevice(Arc<StdMutex<Option<FrameReceiver<RawAudioFrame>>>>);
        impl LocalAudioDevice for LockedMicDevice {
            async fn start_mic_capture(
                &self,
                _: AudioChannels,
            ) -> Result<LocalMicSession, RtcError> {
                let rx = lock_unpoisoned(&self.0).take().unwrap();
                Ok(LocalMicSession::new(rx, Box::new(DummyStopper)))
            }
            async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
                let (tx, _rx) = frame_channel(4);
                Ok(LocalPlaybackSession::new(tx, Box::new(DummyStopper)))
            }
        }

        struct CaptureSfuSession {
            sfu_rx_slot: Arc<StdMutex<Option<FrameReceiver<RawAudioFrame>>>>,
        }
        impl RtcTransportSession for CaptureSfuSession {
            fn local_identity(&self) -> &str {
                "@alice:localhost:8008:ADEV"
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                let slot = Arc::clone(&self.sfu_rx_slot);
                Box::pin(async move {
                    let (tx, rx) = frame_channel(8);
                    *lock_unpoisoned(&slot) = Some(rx);
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct CaptureSfuTransport(Arc<StdMutex<Option<FrameReceiver<RawAudioFrame>>>>);
        impl RtcTransport for CaptureSfuTransport {
            async fn connect(
                &self,
                _: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (_tx, rx) = flume::bounded(8);
                Ok((
                    Box::new(CaptureSfuSession {
                        sfu_rx_slot: Arc::clone(&self.0),
                    }),
                    rx,
                ))
            }
        }

        let (mic_tx, mic_rx) = frame_channel::<RawAudioFrame>(8);
        let sfu_rx_slot = Arc::new(StdMutex::new(None));
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let _ = AtomicBool::new(false);
        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::new(CaptureSfuTransport(Arc::clone(&sfu_rx_slot))),
            Arc::new(LockedMicDevice(Arc::new(StdMutex::new(Some(mic_rx))))),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::SetVoiceInputMode(VoiceInputMode::PushToTalk {
            release_delay_ms: 0,
        }));
        bridge.send(RtcCommand::SetDeafened(true));
        bridge.send(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        // Press PTT while deafened -> PTT must stay blocked and loud mic frame must transmit silence!
        bridge.send(RtcCommand::SetPttPressed(true));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let loud = RawAudioFrame::new_48khz(AudioChannels::Mono, vec![0.5; 480], 10_000).unwrap();
        mic_tx.send_drop_oldest(loud).unwrap();

        let sfu_rx = lock_unpoisoned(&sfu_rx_slot).take().unwrap();
        let forwarded = tokio::time::timeout(Duration::from_secs(2), sfu_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            forwarded.samples().iter().all(|&s| s == 0.0),
            "PTT must never transmit non-zero mic audio while deafened"
        );

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn screenshare_teardown_double_stop_partial_failure_and_leave_call() {
        use ratrix_media::frame_channel;

        #[derive(Default)]
        struct TrackingCounters {
            stopped_count: Arc<AtomicUsize>,
            unpub_video_count: Arc<AtomicUsize>,
            unpub_audio_count: Arc<AtomicUsize>,
            fail_audio_publish: Arc<AtomicBool>,
        }

        struct CountingStopper(Arc<AtomicUsize>);
        impl ScreenshareCaptureStopper for CountingStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let cnt = Arc::clone(&self.0);
                Box::pin(async move {
                    cnt.fetch_add(1, Ordering::SeqCst);
                })
            }
        }

        struct CountingShareProvider(Arc<TrackingCounters>);
        impl ScreenshareCaptureProvider for CountingShareProvider {
            async fn start_capture(
                &self,
                plan: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                let (_vtx, vrx) = frame_channel(2);
                let arx = if plan.config.include_system_audio {
                    let (_atx, arx) = frame_channel(8);
                    Some(arx)
                } else {
                    None
                };
                Ok(CapturedScreenshareStreams::new(
                    vrx,
                    arx,
                    Some(Box::new(CountingStopper(Arc::clone(&self.0.stopped_count)))),
                ))
            }
        }

        struct CountingSession(Arc<TrackingCounters>);
        impl RtcTransportSession for CountingSession {
            fn local_identity(&self) -> &str {
                "@alice:localhost:8008:ADEV"
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, rx) = frame_channel(4);
                    tokio::spawn(async move { while rx.recv().await.is_some() {} });
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                let c = Arc::clone(&self.0.unpub_video_count);
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                let fail = self.0.fail_audio_publish.load(Ordering::SeqCst);
                Box::pin(async move {
                    if fail {
                        Err(RtcError::Transport(
                            "injected audio publish failure".to_owned(),
                        ))
                    } else {
                        Ok(())
                    }
                })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                let c = Arc::clone(&self.0.unpub_audio_count);
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct CountingTransport(Arc<TrackingCounters>);
        impl RtcTransport for CountingTransport {
            async fn connect(
                &self,
                _: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (_tx, rx) = flume::bounded(8);
                Ok((Box::new(CountingSession(Arc::clone(&self.0))), rx))
            }
        }

        let counters = Arc::new(TrackingCounters::default());
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::new(CountingTransport(Arc::clone(&counters))),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(CountingShareProvider(Arc::clone(
                &counters,
            )))),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        // 1. Partial publish failure rolls back capture + video publish and resets active_screenshare.
        counters.fail_audio_publish.store(true, Ordering::SeqCst);
        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig::default()));
        let mut saw_error = false;
        let mut rolled_back = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                match ev {
                    RtcEvent::ErrorOccurred { scope, .. } if scope == "screenshare" => {
                        saw_error = true;
                    }
                    RtcEvent::StateChanged(st) => {
                        rolled_back = st.active_screenshare.is_none() && st.last_error.is_some();
                    }
                    _ => {}
                }
                if saw_error && rolled_back {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(counters.stopped_count.load(Ordering::SeqCst), 1);
        assert!(counters.unpub_video_count.load(Ordering::SeqCst) >= 1);

        // 2. Normal start -> StopScreenshare + double-stop tears down once and resets cleanly.
        counters.fail_audio_publish.store(false, Ordering::SeqCst);
        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig::default()));
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.active_screenshare.is_some() {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        bridge.send(RtcCommand::StopScreenshare);
        bridge.send(RtcCommand::StopScreenshare);
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(counters.stopped_count.load(Ordering::SeqCst), 2);
        let unpub_v_after_double = counters.unpub_video_count.load(Ordering::SeqCst);
        let unpub_a_after_double = counters.unpub_audio_count.load(Ordering::SeqCst);
        assert!(unpub_v_after_double >= 2);
        assert!(unpub_a_after_double >= 2);

        // 3. Start again -> LeaveCall while sharing tears down capture and unpublishes.
        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig::default()));
        tokio::time::sleep(Duration::from_millis(30)).await;
        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(counters.stopped_count.load(Ordering::SeqCst), 3);
        assert!(counters.unpub_video_count.load(Ordering::SeqCst) > unpub_v_after_double);
        assert!(counters.unpub_audio_count.load(Ordering::SeqCst) > unpub_a_after_double);
    }

    #[tokio::test]
    async fn preview_tee_skips_preview_when_disabled_and_notifies_on_external_end() {
        use ratrix_media::PixelFormat;

        let (src_tx, src_rx) = frame_channel::<RawVideoFrame>(8);
        let (enc_tx, enc_rx) = frame_channel::<Arc<RawVideoFrame>>(8);
        let (prev_tx, prev_rx) = frame_channel::<Arc<RawVideoFrame>>(1);
        let (ended_tx, ended_rx) = flume::bounded::<u64>(2);
        let preview_enabled = Arc::new(AtomicBool::new(false));

        let handle = spawn_screenshare_preview_tee(
            src_rx,
            enc_tx,
            prev_tx,
            Arc::clone(&preview_enabled),
            Some((ended_tx, 42)),
        );

        let dummy_frame = |ts_us| {
            RawVideoFrame::new(PixelFormat::Bgra, 2, 2, [8, 0, 0], vec![255u8; 16], ts_us).unwrap()
        };

        // Preview disabled -> 3 frames delivered to encoder, ZERO forwarded to preview.
        src_tx.send_drop_oldest(dummy_frame(1_000)).unwrap();
        src_tx.send_drop_oldest(dummy_frame(2_000)).unwrap();
        src_tx.send_drop_oldest(dummy_frame(3_000)).unwrap();
        for _ in 0..3 {
            let f = tokio::time::timeout(Duration::from_secs(1), enc_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(f.width(), 2);
        }
        assert!(prev_rx.try_recv().is_err());

        // Flip preview_enabled to true -> next frame shares the same Arc across encoder & preview (zero clone).
        preview_enabled.store(true, Ordering::Release);
        src_tx.send_drop_oldest(dummy_frame(4_000)).unwrap();
        let enc_f = tokio::time::timeout(Duration::from_secs(1), enc_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let prev_f = tokio::time::timeout(Duration::from_secs(1), prev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(enc_f.timestamp_us(), 4_000);
        assert_eq!(prev_f.timestamp_us(), 4_000);
        assert!(
            Arc::ptr_eq(&enc_f, &prev_f),
            "preview tee must share the same Arc<RawVideoFrame> without cloning frame bytes"
        );

        // Drop source sender unexpectedly -> notifies external-end channel with generation 42.
        drop(src_tx);
        let ended_gen = tokio::time::timeout(Duration::from_secs(1), ended_rx.recv_async())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ended_gen, 42);
        let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;
    }

    #[test]
    fn should_forward_preview_frame_caps_at_15fps_and_resets_immediately() {
        let t0 = tokio::time::Instant::now();
        let mut last = None;

        assert!(should_forward_preview_frame(
            &mut last,
            t0,
            LOCAL_PREVIEW_MIN_INTERVAL
        ));
        assert!(!should_forward_preview_frame(
            &mut last,
            t0 + Duration::from_millis(33),
            LOCAL_PREVIEW_MIN_INTERVAL
        ));
        assert!(!should_forward_preview_frame(
            &mut last,
            t0 + Duration::from_millis(65),
            LOCAL_PREVIEW_MIN_INTERVAL
        ));
        assert!(should_forward_preview_frame(
            &mut last,
            t0 + Duration::from_millis(67),
            LOCAL_PREVIEW_MIN_INTERVAL
        ));

        // Resetting when disabled makes the next frame forward immediately.
        last = None;
        assert!(should_forward_preview_frame(
            &mut last,
            t0 + Duration::from_millis(70),
            LOCAL_PREVIEW_MIN_INTERVAL
        ));
    }

    #[tokio::test]
    async fn preview_tee_throttles_preview_to_15fps_without_throttling_broadcast_encode() {
        use ratrix_media::PixelFormat;

        let (src_tx, src_rx) = frame_channel::<RawVideoFrame>(16);
        let (enc_tx, enc_rx) = frame_channel::<Arc<RawVideoFrame>>(16);
        let (prev_tx, prev_rx) = frame_channel::<Arc<RawVideoFrame>>(1);
        let preview_enabled = Arc::new(AtomicBool::new(true));

        let handle = spawn_screenshare_preview_tee(
            src_rx,
            enc_tx,
            prev_tx,
            Arc::clone(&preview_enabled),
            None,
        );

        let dummy_frame = |ts_us| {
            RawVideoFrame::new(PixelFormat::Bgra, 2, 2, [8, 0, 0], vec![255u8; 16], ts_us).unwrap()
        };

        // Rapid burst of 10 frames within < 10 ms:
        // ALL 10 reach broadcast encode_rx, while ONLY 1 reaches preview_rx.
        for i in 1..=10 {
            src_tx.send_drop_oldest(dummy_frame(i * 1_000)).unwrap();
        }
        for i in 1..=10 {
            let f = tokio::time::timeout(Duration::from_secs(1), enc_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(f.timestamp_us(), i * 1_000);
        }
        let first_prev = tokio::time::timeout(Duration::from_secs(1), prev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(first_prev.timestamp_us(), 1_000);
        assert!(
            prev_rx.try_recv().is_err(),
            "burst frames inside 66.6ms preview window must not forward"
        );

        // Wait past the 15 FPS window -> next frame reaches both encode and preview.
        tokio::time::sleep(Duration::from_millis(75)).await;
        src_tx.send_drop_oldest(dummy_frame(99_000)).unwrap();
        let enc_after = tokio::time::timeout(Duration::from_secs(1), enc_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let prev_after = tokio::time::timeout(Duration::from_secs(1), prev_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(enc_after.timestamp_us(), 99_000);
        assert_eq!(prev_after.timestamp_us(), 99_000);

        drop(src_tx);
        let _ = tokio::time::timeout(Duration::from_secs(1), handle).await;
    }

    #[tokio::test]
    async fn stop_screenshare_and_external_portal_end_teardown_cleanly() {
        let src_tx_slot = Arc::new(StdMutex::new(None::<FrameSender<RawVideoFrame>>));
        let stop_count = Arc::new(AtomicUsize::new(0));
        let unpub_v_count = Arc::new(AtomicUsize::new(0));
        let stats_poll_count = Arc::new(AtomicUsize::new(0));

        struct PortalStopper(Arc<AtomicUsize>);
        impl ScreenshareCaptureStopper for PortalStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let c = Arc::clone(&self.0);
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                })
            }
        }

        struct PortalProvider {
            tx_slot: Arc<StdMutex<Option<FrameSender<RawVideoFrame>>>>,
            stop_count: Arc<AtomicUsize>,
        }
        impl ScreenshareCaptureProvider for PortalProvider {
            async fn start_capture(
                &self,
                _: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                let (tx, rx) = frame_channel::<RawVideoFrame>(4);
                *lock_unpoisoned(&self.tx_slot) = Some(tx);
                Ok(CapturedScreenshareStreams::new(
                    rx,
                    None,
                    Some(Box::new(PortalStopper(Arc::clone(&self.stop_count)))),
                ))
            }
        }

        struct PortalSession {
            unpub_v_count: Arc<AtomicUsize>,
            stats_poll_count: Arc<AtomicUsize>,
        }
        impl RtcTransportSession for PortalSession {
            fn local_identity(&self) -> &str {
                "@alice:localhost:8008:ADEV"
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, rx) = frame_channel(4);
                    tokio::spawn(async move { while rx.recv().await.is_some() {} });
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                spec: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async move {
                    tokio::spawn(async move { while spec.frames.recv().await.is_some() {} });
                    Ok(())
                })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                let c = Arc::clone(&self.unpub_v_count);
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                let c = self.stats_poll_count.fetch_add(1, Ordering::SeqCst);
                Box::pin(async move {
                    // Simulate historical OutboundRtp video residue even after StopScreenshare.
                    Ok(RawTransportStats {
                        timestamp_ms: (c as u64 + 1) * 1_000,
                        active_video_codec: Some(ratrix_media::VideoCodec::H264),
                        active_resolution: Some((1920, 1080)),
                        reported_fps: Some(30.0),
                        encoder_implementation: Some("OpenH264".to_owned()),
                        ..Default::default()
                    })
                })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct PortalTransport(Arc<AtomicUsize>, Arc<AtomicUsize>);
        impl RtcTransport for PortalTransport {
            async fn connect(
                &self,
                _: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (_tx, rx) = flume::bounded(8);
                Ok((
                    Box::new(PortalSession {
                        unpub_v_count: Arc::clone(&self.0),
                        stats_poll_count: Arc::clone(&self.1),
                    }),
                    rx,
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::new(PortalTransport(
                Arc::clone(&unpub_v_count),
                Arc::clone(&stats_poll_count),
            )),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(PortalProvider {
                tx_slot: Arc::clone(&src_tx_slot),
                stop_count: Arc::clone(&stop_count),
            })),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!voice:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        // 1. Start screenshare -> LocalScreensharePreviewAttached + active_screenshare set.
        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        }));
        let mut saw_attached = false;
        let mut saw_active = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                match ev {
                    RtcEvent::LocalScreensharePreviewAttached { .. } => saw_attached = true,
                    RtcEvent::StateChanged(st) if st.active_screenshare.is_some() => {
                        saw_active = true
                    }
                    _ => {}
                }
                if saw_attached && saw_active {
                    break;
                }
            }
        })
        .await
        .unwrap();

        // 2. Explicit StopScreenshare -> LocalScreensharePreviewDetached + cleared telemetry,
        // and subsequent 1 Hz tick suppresses stale OutboundRtp video stats.
        bridge.send(RtcCommand::StopScreenshare);
        let mut saw_detached = false;
        let mut saw_cleared_state = false;
        let mut saw_cleared_tick = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                match ev {
                    RtcEvent::LocalScreensharePreviewDetached => saw_detached = true,
                    RtcEvent::StateChanged(st) if st.active_screenshare.is_none() => {
                        saw_cleared_state = true
                    }
                    RtcEvent::TelemetryTick(t)
                        if t.video_codec.is_none() && t.resolution.is_none() =>
                    {
                        saw_cleared_tick = true
                    }
                    _ => {}
                }
                if saw_detached && saw_cleared_state && saw_cleared_tick {
                    break;
                }
            }
        })
        .await
        .unwrap();

        // 3. Restart screenshare, then simulate external KDE portal stop by dropping capture sender ->
        // RtcActor must automatically trigger teardown + emit LocalScreensharePreviewDetached.
        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if matches!(ev, RtcEvent::LocalScreensharePreviewAttached { .. }) {
                    break;
                }
            }
        })
        .await
        .unwrap();
        let captured_sender = lock_unpoisoned(&src_tx_slot).take().unwrap();
        drop(captured_sender);

        let mut ext_detached = false;
        let mut ext_cleared = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                match ev {
                    RtcEvent::LocalScreensharePreviewDetached => ext_detached = true,
                    RtcEvent::StateChanged(st) if st.active_screenshare.is_none() => {
                        ext_cleared = true
                    }
                    _ => {}
                }
                if ext_detached && ext_cleared {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(unpub_v_count.load(Ordering::SeqCst) >= 2);
        assert!(stop_count.load(Ordering::SeqCst) >= 2);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_rejects_spoofed_wrong_room_wrong_call_oversized_and_non_member_call_keys() {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        for _ in 0..20 {
            if let Ok(RtcEvent::StateChanged(st)) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if st.connection == CallConnectionState::Connected {
                    break;
                }
            }
        }

        let sig_sub_tx = sig.sub_tx.lock().unwrap().clone().unwrap();
        let bob_key_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, [0x44u8; 32]);

        // Register @bob:localhost:8008:BDEV as an active call member.
        sig_sub_tx
            .send_async(SignallingEvent::MembersSnapshot {
                room_id: "!r:localhost:8008".to_owned(),
                members: vec![CallMemberRecord {
                    user_id: "@bob:localhost:8008".to_owned(),
                    device_id: "BDEV".to_owned(),
                    state_key: "_@bob:localhost:8008_BDEV_m.call".to_owned(),
                    created_ts_ms: now_ms(),
                    expires_ms: 60_000,
                    foci_preferred: vec![],
                }],
            })
            .await
            .unwrap();

        // 1. Mismatched room_id -> rejected.
        sig_sub_tx
            .send_async(SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@bob:localhost:8008".to_owned(),
                payload: crate::signalling::EncryptionKeysPayload {
                    room_id: Some("!other:localhost:8008".to_owned()),
                    call_id: String::new(),
                    device_id: "BDEV".to_owned(),
                    sent_ts: Some(1),
                    keys: vec![crate::signalling::EncodedMediaKey {
                        index: 0,
                        key: bob_key_b64.clone(),
                    }],
                },
            })
            .await
            .unwrap();

        // 2. Non-empty call_id -> rejected.
        sig_sub_tx
            .send_async(SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@bob:localhost:8008".to_owned(),
                payload: crate::signalling::EncryptionKeysPayload {
                    room_id: Some("!r:localhost:8008".to_owned()),
                    call_id: "wrong-call".to_owned(),
                    device_id: "BDEV".to_owned(),
                    sent_ts: Some(1),
                    keys: vec![crate::signalling::EncodedMediaKey {
                        index: 1,
                        key: bob_key_b64.clone(),
                    }],
                },
            })
            .await
            .unwrap();

        // 3. Empty device_id -> rejected.
        sig_sub_tx
            .send_async(SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@bob:localhost:8008".to_owned(),
                payload: crate::signalling::EncryptionKeysPayload {
                    room_id: Some("!r:localhost:8008".to_owned()),
                    call_id: String::new(),
                    device_id: String::new(),
                    sent_ts: Some(1),
                    keys: vec![crate::signalling::EncodedMediaKey {
                        index: 2,
                        key: bob_key_b64.clone(),
                    }],
                },
            })
            .await
            .unwrap();

        // 4. Oversized keys.len() > MAX_ENCRYPTION_KEYS_PER_PAYLOAD -> rejected.
        sig_sub_tx
            .send_async(SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@bob:localhost:8008".to_owned(),
                payload: crate::signalling::EncryptionKeysPayload {
                    room_id: Some("!r:localhost:8008".to_owned()),
                    call_id: String::new(),
                    device_id: "BDEV".to_owned(),
                    sent_ts: Some(1),
                    keys: (0..=MAX_ENCRYPTION_KEYS_PER_PAYLOAD as u8)
                        .map(|idx| crate::signalling::EncodedMediaKey {
                            index: idx,
                            key: bob_key_b64.clone(),
                        })
                        .collect(),
                },
            })
            .await
            .unwrap();

        // 5. Non-member sender (@mallory) -> rejected.
        sig_sub_tx
            .send_async(SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@mallory:evil.example".to_owned(),
                payload: crate::signalling::EncryptionKeysPayload {
                    room_id: Some("!r:localhost:8008".to_owned()),
                    call_id: String::new(),
                    device_id: "MDEV".to_owned(),
                    sent_ts: Some(1),
                    keys: vec![crate::signalling::EncodedMediaKey {
                        index: 0,
                        key: bob_key_b64,
                    }],
                },
            })
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(
            tr.installed_keys.lock().unwrap().is_empty(),
            "none of the spoofed/invalid/non-member keys may be installed"
        );

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_enforces_soundboard_rate_limit_across_initial_connect_burst() {
        struct BurstConnectTransport;
        impl RtcTransport for BurstConnectTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (tx, rx) = flume::bounded(32);
                let payload =
                    br#"{"url":"mxc://localhost:8008/airhorn","shortcode":"airhorn"}"#.to_vec();
                for _ in 0..5 {
                    tx.send(TransportEvent::DataPacketReceived {
                        participant_id: Some("@bob:localhost:8008:BDEV".to_owned()),
                        topic: Some(SOUNDBOARD_DATA_TOPIC.to_owned()),
                        payload: payload.clone(),
                        reliable: true,
                        was_encrypted: true,
                    })
                    .unwrap();
                }
                Ok((
                    Box::new(MockSession {
                        local_id: req.local_sfu_identity.clone(),
                        installed_keys: Arc::new(StdMutex::new(Vec::new())),
                        screenshare_published: Arc::new(AtomicBool::new(false)),
                        disconnected: Arc::new(AtomicBool::new(false)),
                    }),
                    rx,
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::new(BurstConnectTransport),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });

        let mut accepted = 0usize;
        let mut rate_limited = 0usize;
        tokio::time::timeout(Duration::from_secs(2), async {
            while accepted + rate_limited < 5 {
                match bridge.evt_rx.recv_async().await.unwrap() {
                    RtcEvent::SoundboardPlayReceived { .. } => accepted += 1,
                    RtcEvent::SoundboardPacketRejected { reason, .. }
                        if reason == "rate_limited" =>
                    {
                        rate_limited += 1;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("initial burst events drained");

        assert_eq!(accepted, 3);
        assert_eq!(rate_limited, 2);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_surfaces_e2ee_ratchet_failure_on_peer_departure() {
        struct FailingRatchetSession {
            local_id: String,
        }
        impl RtcTransportSession for FailingRatchetSession {
            fn local_identity(&self) -> &str {
                &self.local_id
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Err(RtcError::E2ee("injected ratchet failure".to_owned())) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, rx) = frame_channel(4);
                    tokio::spawn(async move { while rx.recv().await.is_some() {} });
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct FailingRatchetTransport;
        impl RtcTransport for FailingRatchetTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (_tx, rx) = flume::bounded(8);
                Ok((
                    Box::new(FailingRatchetSession {
                        local_id: req.local_sfu_identity.clone(),
                    }),
                    rx,
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            Arc::new(MockJwt),
            Arc::new(FailingRatchetTransport),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        for _ in 0..20 {
            if let Ok(RtcEvent::StateChanged(st)) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if st.connection == CallConnectionState::Connected {
                    break;
                }
            }
        }

        let sig_sub_tx = sig.sub_tx.lock().unwrap().clone().unwrap();
        // Bob joins then leaves -> triggers local ratchet failure.
        sig_sub_tx
            .send_async(SignallingEvent::MembersSnapshot {
                room_id: "!r:localhost:8008".to_owned(),
                members: vec![CallMemberRecord {
                    user_id: "@bob:localhost:8008".to_owned(),
                    device_id: "BDEV".to_owned(),
                    state_key: "_@bob:localhost:8008_BDEV_m.call".to_owned(),
                    created_ts_ms: now_ms(),
                    expires_ms: 60_000,
                    foci_preferred: vec![],
                }],
            })
            .await
            .unwrap();
        sig_sub_tx
            .send_async(SignallingEvent::MembersSnapshot {
                room_id: "!r:localhost:8008".to_owned(),
                members: vec![],
            })
            .await
            .unwrap();

        let mut saw_ratchet_err = false;
        let mut saw_e2ee_error_state = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                match ev {
                    RtcEvent::ErrorOccurred { scope, message }
                        if scope == "e2ee_ratchet"
                            && message.contains("injected ratchet failure") =>
                    {
                        saw_ratchet_err = true;
                    }
                    RtcEvent::StateChanged(st)
                        if matches!(
                            st.telemetry.e2ee_status,
                            CallE2eeStatus::Error { ref reason } if reason.contains("RatchetFailed")
                        ) =>
                    {
                        saw_e2ee_error_state = true;
                    }
                    _ => {}
                }
                if saw_ratchet_err && saw_e2ee_error_state {
                    break;
                }
            }
        })
        .await
        .expect("ratchet failure must surface ErrorOccurred and CallE2eeStatus::Error");

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn screenshare_stop_releases_handles_drains_channels_and_is_idempotent() {
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct ReleaseCounters {
            stopper_calls: AtomicUsize,
            unpub_video_calls: AtomicUsize,
            unpub_audio_calls: AtomicUsize,
            video_published: AtomicBool,
            audio_published: AtomicBool,
            video_tx: StdMutex<Option<FrameSender<RawVideoFrame>>>,
            audio_tx: StdMutex<Option<FrameSender<RawAudioFrame>>>,
        }

        struct ReleaseStopper(Arc<ReleaseCounters>);
        impl ScreenshareCaptureStopper for ReleaseStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let c = Arc::clone(&self.0);
                Box::pin(async move {
                    c.stopper_calls.fetch_add(1, Ordering::SeqCst);
                })
            }
        }

        struct ReleaseShareProvider(Arc<ReleaseCounters>);
        impl ScreenshareCaptureProvider for ReleaseShareProvider {
            async fn start_capture(
                &self,
                plan: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                let (vtx, vrx) = frame_channel(2);
                let frame = RawVideoFrame::new(
                    ratrix_media::PixelFormat::Bgra,
                    4,
                    4,
                    [16, 0, 0],
                    vec![0u8; 64],
                    1,
                )
                .unwrap();
                let _ = vtx.send_drop_oldest(frame);
                *lock_unpoisoned(&self.0.video_tx) = Some(vtx);

                let arx = if plan.config.include_system_audio {
                    let (atx, arx) = frame_channel(8);
                    let aframe =
                        RawAudioFrame::new_48khz(AudioChannels::Stereo, vec![0.1f32; 960], 1)
                            .unwrap();
                    let _ = atx.send_drop_oldest(aframe);
                    *lock_unpoisoned(&self.0.audio_tx) = Some(atx);
                    Some(arx)
                } else {
                    None
                };

                Ok(CapturedScreenshareStreams::new(
                    vrx,
                    arx,
                    Some(Box::new(ReleaseStopper(Arc::clone(&self.0)))),
                ))
            }
        }

        struct ReleaseSession {
            counters: Arc<ReleaseCounters>,
            video_rx: Option<FrameReceiver<Arc<RawVideoFrame>>>,
            audio_rx: Option<FrameReceiver<RawAudioFrame>>,
        }
        impl RtcTransportSession for ReleaseSession {
            fn local_identity(&self) -> &str {
                "@alice:localhost:8008:ADEV"
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, rx) = frame_channel(4);
                    tokio::spawn(async move { while rx.recv().await.is_some() {} });
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                spec: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.video_rx = Some(spec.frames);
                self.counters.video_published.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.video_rx.take();
                self.counters.video_published.store(false, Ordering::SeqCst);
                self.counters
                    .unpub_video_calls
                    .fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                spec: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.audio_rx = Some(spec.frames);
                self.counters.audio_published.store(true, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.audio_rx.take();
                self.counters.audio_published.store(false, Ordering::SeqCst);
                self.counters
                    .unpub_audio_calls
                    .fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct ReleaseTransport(Arc<ReleaseCounters>);
        impl RtcTransport for ReleaseTransport {
            async fn connect(
                &self,
                _: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (_tx, rx) = flume::bounded(8);
                Ok((
                    Box::new(ReleaseSession {
                        counters: Arc::clone(&self.0),
                        video_rx: None,
                        audio_rx: None,
                    }),
                    rx,
                ))
            }
        }

        let counters = Arc::new(ReleaseCounters::default());
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::new(ReleaseTransport(Arc::clone(&counters))),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(ReleaseShareProvider(Arc::clone(
                &counters,
            )))),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: true,
            ..Default::default()
        }));
        let mut preview_rx_opt = None;
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut active_share = false;
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                match ev {
                    RtcEvent::LocalScreensharePreviewAttached { frames } => {
                        preview_rx_opt = Some(frames);
                    }
                    RtcEvent::StateChanged(st) if st.active_screenshare.is_some() => {
                        active_share = true;
                    }
                    _ => {}
                }
                if preview_rx_opt.is_some() && active_share {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(counters.video_published.load(Ordering::SeqCst));
        assert!(counters.audio_published.load(Ordering::SeqCst));
        drop(preview_rx_opt);

        // First StopScreenshare must immediately stop capture, drop receivers, and unpublish tracks.
        bridge.send(RtcCommand::StopScreenshare);
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut detached = false;
            let mut cleared = false;
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                match ev {
                    RtcEvent::LocalScreensharePreviewDetached => detached = true,
                    RtcEvent::StateChanged(st) if st.active_screenshare.is_none() => cleared = true,
                    _ => {}
                }
                if detached && cleared {
                    break;
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(counters.stopper_calls.load(Ordering::SeqCst), 1);
        assert!(!counters.video_published.load(Ordering::SeqCst));
        assert!(!counters.audio_published.load(Ordering::SeqCst));
        assert!(counters.unpub_video_calls.load(Ordering::SeqCst) >= 1);
        assert!(counters.unpub_audio_calls.load(Ordering::SeqCst) >= 1);
        assert!(lock_unpoisoned(&counters.video_tx)
            .as_ref()
            .unwrap()
            .is_closed());
        assert!(lock_unpoisoned(&counters.audio_tx)
            .as_ref()
            .unwrap()
            .is_closed());

        // Second StopScreenshare + LeaveCall must be idempotent (no duplicate capture stopper calls).
        bridge.send(RtcCommand::StopScreenshare);
        bridge.send(RtcCommand::LeaveCall);
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Idle {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(counters.stopper_calls.load(Ordering::SeqCst), 1);

        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn unexpected_disconnect_and_rejoin_tears_down_prior_screenshare_and_audio_cleanly() {
        use std::sync::atomic::AtomicUsize;

        #[derive(Default)]
        struct ReconnectCounters {
            stopper_calls: AtomicUsize,
            unpub_video_calls: AtomicUsize,
            unpub_audio_calls: AtomicUsize,
            disconnect_calls: AtomicUsize,
            mic_stops: AtomicUsize,
            playback_stops: AtomicUsize,
            transport_txs: StdMutex<Vec<flume::Sender<TransportEvent>>>,
            share_video_tx: StdMutex<Option<FrameSender<RawVideoFrame>>>,
            share_audio_tx: StdMutex<Option<FrameSender<RawAudioFrame>>>,
        }

        struct CountingAudioStopper {
            counters: Arc<ReconnectCounters>,
            is_mic: bool,
        }
        impl crate::traits::AudioDeviceStopper for CountingAudioStopper {
            fn signal_stop(&self) {}
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let c = Arc::clone(&self.counters);
                let is_mic = self.is_mic;
                Box::pin(async move {
                    if is_mic {
                        c.mic_stops.fetch_add(1, Ordering::SeqCst);
                    } else {
                        c.playback_stops.fetch_add(1, Ordering::SeqCst);
                    }
                })
            }
        }

        struct CountingAudioDevice(Arc<ReconnectCounters>);
        impl LocalAudioDevice for CountingAudioDevice {
            async fn start_mic_capture(
                &self,
                _: AudioChannels,
            ) -> Result<LocalMicSession, RtcError> {
                let (_tx, rx) = frame_channel(4);
                Ok(LocalMicSession::new(
                    rx,
                    Box::new(CountingAudioStopper {
                        counters: Arc::clone(&self.0),
                        is_mic: true,
                    }),
                ))
            }
            async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
                let (tx, _rx) = frame_channel(4);
                Ok(LocalPlaybackSession::new(
                    tx,
                    Box::new(CountingAudioStopper {
                        counters: Arc::clone(&self.0),
                        is_mic: false,
                    }),
                ))
            }
        }

        struct CountingShareStopper(Arc<ReconnectCounters>);
        impl ScreenshareCaptureStopper for CountingShareStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let c = Arc::clone(&self.0);
                Box::pin(async move {
                    c.stopper_calls.fetch_add(1, Ordering::SeqCst);
                })
            }
        }

        struct ReconnectShareProvider(Arc<ReconnectCounters>);
        impl ScreenshareCaptureProvider for ReconnectShareProvider {
            async fn start_capture(
                &self,
                _: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                let (vtx, vrx) = frame_channel(2);
                let (atx, arx) = frame_channel(8);
                *lock_unpoisoned(&self.0.share_video_tx) = Some(vtx);
                *lock_unpoisoned(&self.0.share_audio_tx) = Some(atx);
                Ok(CapturedScreenshareStreams::new(
                    vrx,
                    Some(arx),
                    Some(Box::new(CountingShareStopper(Arc::clone(&self.0)))),
                ))
            }
        }

        struct ReconnectSession(Arc<ReconnectCounters>);
        impl RtcTransportSession for ReconnectSession {
            fn local_identity(&self) -> &str {
                "@alice:localhost:8008:ADEV"
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, rx) = frame_channel(4);
                    tokio::spawn(async move { while rx.recv().await.is_some() {} });
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.0.unpub_video_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.0.unpub_audio_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.0.disconnect_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
        }

        struct ReconnectTransport(Arc<ReconnectCounters>);
        impl RtcTransport for ReconnectTransport {
            async fn connect(
                &self,
                _: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (tx, rx) = flume::bounded(16);
                lock_unpoisoned(&self.0.transport_txs).push(tx);
                Ok((Box::new(ReconnectSession(Arc::clone(&self.0))), rx))
            }
        }

        let counters = Arc::new(ReconnectCounters::default());
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::new(ReconnectTransport(Arc::clone(&counters))),
            Arc::new(CountingAudioDevice(Arc::clone(&counters))),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(ReconnectShareProvider(Arc::clone(
                &counters,
            )))),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r1:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: true,
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.active_screenshare.is_some() {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        let tx1 = lock_unpoisoned(&counters.transport_txs)[0].clone();
        tx1.send_async(TransportEvent::Reconnecting).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Reconnecting {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        tx1.send_async(TransportEvent::Reconnected).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected
                        && st.active_screenshare.is_some()
                    {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        // Unexpected disconnect must tear down screenshare, audio, and session cleanly.
        tx1.send_async(TransportEvent::Disconnected {
            reason: Some("network lost".to_owned()),
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if matches!(st.connection, CallConnectionState::Failed(_))
                        && st.active_screenshare.is_none()
                    {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(counters.stopper_calls.load(Ordering::SeqCst), 1);
        assert!(counters.unpub_video_calls.load(Ordering::SeqCst) >= 1);
        assert!(counters.unpub_audio_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(counters.disconnect_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.mic_stops.load(Ordering::SeqCst), 1);
        assert_eq!(counters.playback_stops.load(Ordering::SeqCst), 1);

        // Re-joining a new call must succeed cleanly with zero leftover state.
        bridge.send(RtcCommand::JoinCall {
            room_id: "!r2:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected
                        && st.active_room_id.as_deref() == Some("!r2:localhost:8008")
                    {
                        assert!(st.active_screenshare.is_none());
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(lock_unpoisoned(&counters.transport_txs).len(), 2);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn screenshare_audio_start_mid_share_toggle_and_stop_preserves_video_and_mic() {
        #[derive(Default)]
        struct ToggleCounters {
            video_pub_calls: std::sync::atomic::AtomicUsize,
            audio_pub_calls: std::sync::atomic::AtomicUsize,
            unpub_video_calls: std::sync::atomic::AtomicUsize,
            unpub_audio_calls: std::sync::atomic::AtomicUsize,
            unpub_mic_calls: std::sync::atomic::AtomicUsize,
            video_stopper_calls: std::sync::atomic::AtomicUsize,
            audio_stopper_calls: std::sync::atomic::AtomicUsize,
            start_audio_calls: std::sync::atomic::AtomicUsize,
            live_video_txs: StdMutex<Vec<FrameSender<RawVideoFrame>>>,
            live_audio_txs: StdMutex<Vec<FrameSender<RawAudioFrame>>>,
        }

        struct ToggleStopper {
            counters: Arc<ToggleCounters>,
            is_audio: bool,
        }
        impl ScreenshareCaptureStopper for ToggleStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let c = Arc::clone(&self.counters);
                let is_audio = self.is_audio;
                Box::pin(async move {
                    if is_audio {
                        c.audio_stopper_calls.fetch_add(1, Ordering::SeqCst);
                    } else {
                        c.video_stopper_calls.fetch_add(1, Ordering::SeqCst);
                    }
                })
            }
        }

        struct ToggleShareProvider(Arc<ToggleCounters>);
        impl ScreenshareCaptureProvider for ToggleShareProvider {
            async fn start_capture(
                &self,
                plan: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                let (vtx, vrx) = frame_channel(2);
                lock_unpoisoned(&self.0.live_video_txs).push(vtx);
                let (audio, audio_stopper) = if plan.config.include_system_audio {
                    let (atx, arx) = frame_channel(8);
                    lock_unpoisoned(&self.0.live_audio_txs).push(atx);
                    (
                        Some(arx),
                        Some(Box::new(ToggleStopper {
                            counters: Arc::clone(&self.0),
                            is_audio: true,
                        })
                            as Box<dyn ScreenshareCaptureStopper>),
                    )
                } else {
                    (None, None)
                };
                Ok(CapturedScreenshareStreams::new(
                    vrx,
                    audio,
                    Some(Box::new(ToggleStopper {
                        counters: Arc::clone(&self.0),
                        is_audio: false,
                    })),
                )
                .with_audio_stopper(audio_stopper))
            }

            async fn start_audio_capture(&self) -> Result<CapturedScreenshareAudio, RtcError> {
                self.0.start_audio_calls.fetch_add(1, Ordering::SeqCst);
                let (atx, arx) = frame_channel(8);
                lock_unpoisoned(&self.0.live_audio_txs).push(atx);
                Ok(CapturedScreenshareAudio {
                    frames: arx,
                    stopper: Some(Box::new(ToggleStopper {
                        counters: Arc::clone(&self.0),
                        is_audio: true,
                    })),
                    ended: None,
                    warning: None,
                })
            }
        }

        struct ToggleSession(Arc<ToggleCounters>);
        impl RtcTransportSession for ToggleSession {
            fn local_identity(&self) -> &str {
                "@alice:localhost:8008:ADEV"
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, _rx) = frame_channel(8);
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.0.unpub_mic_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.0.video_pub_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.0.unpub_video_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.0.audio_pub_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.0.unpub_audio_calls.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<
                Box<
                    dyn Future<Output = Result<crate::telemetry::RawTransportStats, RtcError>>
                        + Send
                        + '_,
                >,
            > {
                Box::pin(async { Ok(Default::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct ToggleTransport(Arc<ToggleCounters>);
        impl RtcTransport for ToggleTransport {
            async fn connect(
                &self,
                _req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (_tx, rx) = flume::bounded(16);
                Ok((Box::new(ToggleSession(Arc::clone(&self.0))), rx))
            }
        }

        let counters = Arc::new(ToggleCounters::default());
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::new(ToggleTransport(Arc::clone(&counters))),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(ToggleShareProvider(Arc::clone(&counters)))),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: true,
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.active_screenshare.is_some() && st.local_screenshare_audio_active {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(counters.video_pub_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.audio_pub_calls.load(Ordering::SeqCst), 1);
        let unpub_video_before_toggle = counters.unpub_video_calls.load(Ordering::SeqCst);

        // Toggle audio off mid-share -> tears down audio only; video & mic stay untouched.
        bridge.send(RtcCommand::SetScreenshareAudioEnabled { enabled: false });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.active_screenshare.is_some() && !st.local_screenshare_audio_active {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        // `StateChanged` is emitted before the `SetScreenshareAudioEnabled { enabled: false }`
        // effect finishes running `stop_screenshare_audio_only`; yield briefly so the effect runs.
        tokio::task::yield_now().await;
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert_eq!(counters.audio_stopper_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.video_stopper_calls.load(Ordering::SeqCst), 0);
        assert!(counters.unpub_audio_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            counters.unpub_video_calls.load(Ordering::SeqCst),
            unpub_video_before_toggle
        );
        assert_eq!(counters.unpub_mic_calls.load(Ordering::SeqCst), 0);

        // Toggle audio back on mid-share -> starts audio without restarting video.
        bridge.send(RtcCommand::SetScreenshareAudioEnabled { enabled: true });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.active_screenshare.is_some() && st.local_screenshare_audio_active {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(counters.start_audio_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.video_pub_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.audio_pub_calls.load(Ordering::SeqCst), 2);

        // StopScreenshare tears down both video & audio while keeping call Connected and mic untouched.
        bridge.send(RtcCommand::StopScreenshare);
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.active_screenshare.is_none() && !st.local_screenshare_audio_active {
                        assert_eq!(st.connection, CallConnectionState::Connected);
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(counters.video_stopper_calls.load(Ordering::SeqCst), 1);
        assert_eq!(counters.audio_stopper_calls.load(Ordering::SeqCst), 2);
        assert_eq!(counters.unpub_mic_calls.load(Ordering::SeqCst), 0);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn screenshare_audio_loopback_failure_is_non_fatal_and_keeps_video_running() {
        #[derive(Default)]
        struct NoSinkShareProvider(StdMutex<Vec<FrameSender<RawVideoFrame>>>);
        impl ScreenshareCaptureProvider for NoSinkShareProvider {
            async fn start_capture(
                &self,
                _plan: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                let (vtx, vrx) = frame_channel(2);
                lock_unpoisoned(&self.0).push(vtx);
                Ok(CapturedScreenshareStreams::new(vrx, None, None)
                    .with_audio_warning(Some("no audio sink available".to_owned())))
            }

            async fn start_audio_capture(&self) -> Result<CapturedScreenshareAudio, RtcError> {
                Err(RtcError::AudioDevice(
                    "no audio sink available for toggle".to_owned(),
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(NoSinkShareProvider::default())),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: true,
            ..Default::default()
        }));
        let mut saw_warning = false;
        let mut saw_video_active = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                match ev {
                    RtcEvent::ErrorOccurred { scope, .. } if scope == "screenshare_audio" => {
                        saw_warning = true;
                    }
                    RtcEvent::StateChanged(st) if st.active_screenshare.is_some() => {
                        assert!(!st.local_screenshare_audio_active);
                        saw_video_active = true;
                    }
                    _ => {}
                }
                if saw_warning && saw_video_active {
                    break;
                }
            }
        })
        .await
        .unwrap();
        assert!(tr.screenshare_published.load(Ordering::SeqCst));

        // Mid-share audio enable failure must also be non-fatal and keep video active.
        bridge.send(RtcCommand::SetScreenshareAudioEnabled { enabled: true });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::ErrorOccurred { scope, message } = ev {
                    if scope == "screenshare_audio" && message.contains("toggle") {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn remote_screenshare_audio_badge_and_independent_mixer_routing() {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(ChannelScreenshareProvider::default())),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();

        let (_sa_tx, sa_rx) = frame_channel::<RawAudioFrame>(8);
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                track_id: "TR_SCREEN_AUDIO".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
                frames: sa_rx,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st
                        .participants
                        .get("@bob:localhost:8008:BDEV")
                        .is_some_and(|p| p.has_screenshare_audio)
                    {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackUnsubscribed {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                track_id: "TR_SCREEN_AUDIO".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st
                        .participants
                        .get("@bob:localhost:8008:BDEV")
                        .is_some_and(|p| p.has_screenshare_audio && !p.screenshare_audio_subscribed)
                    {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackUnpublished {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                track_id: "TR_SCREEN_AUDIO".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st
                        .participants
                        .get("@bob:localhost:8008:BDEV")
                        .is_some_and(|p| {
                            !p.has_screenshare_audio && p.screenshare_audio_track_ids.is_empty()
                        })
                    {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn playback_mixer_isolates_voice_and_screenshare_gains_and_persists_across_rejoin() {
        use crate::traits::AudioDeviceStopper;
        use ratrix_media::frame_channel;
        use std::sync::atomic::AtomicBool;

        struct CapturingAudioDevice {
            playback_rx: StdMutex<Option<FrameReceiver<RawAudioFrame>>>,
        }
        struct DummyStopper;
        impl AudioDeviceStopper for DummyStopper {
            fn signal_stop(&self) {}
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
        }
        impl LocalAudioDevice for CapturingAudioDevice {
            async fn start_mic_capture(
                &self,
                _channels: AudioChannels,
            ) -> Result<LocalMicSession, RtcError> {
                let (_tx, rx) = frame_channel(4);
                Ok(LocalMicSession::new(rx, Box::new(DummyStopper)))
            }
            async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
                let (tx, rx) = frame_channel(64);
                *lock_unpoisoned(&self.playback_rx) = Some(rx);
                Ok(LocalPlaybackSession::with_output_mute_flag(
                    tx,
                    Box::new(DummyStopper),
                    Arc::new(AtomicBool::new(false)),
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(CapturingAudioDevice {
            playback_rx: StdMutex::new(None),
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::clone(&audio),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(ChannelScreenshareProvider::default())),
        ));

        // Hydrate a custom override before joining.
        let mut hydrated = HashMap::new();
        hydrated.insert(
            "@bob:localhost:8008".to_owned(),
            ParticipantVolumeOverride {
                voice_gain: 0.5,
                voice_muted: false,
                screenshare_gain: 0.25,
                screenshare_muted: false,
            },
        );
        bridge.send(RtcCommand::HydrateParticipantVolumes {
            overrides: hydrated,
        });
        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        let playback_rx = lock_unpoisoned(&audio.playback_rx).take().unwrap();
        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();

        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: "@bob:localhost:8008:DEV1".to_owned(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();

        let (v_tx, v_rx) = frame_channel::<RawAudioFrame>(16);
        let (s_tx, s_rx) = frame_channel::<RawAudioFrame>(16);
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: "@bob:localhost:8008:DEV1".to_owned(),
                track_id: "V1".to_owned(),
                role: AudioTrackRole::Voice,
                frames: v_rx,
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: "@bob:localhost:8008:DEV1".to_owned(),
                track_id: "S1".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
                frames: s_rx,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st
                        .participants
                        .get("@bob:localhost:8008:DEV1")
                        .is_some_and(|p| p.has_screenshare_audio && p.voice_gain == 0.5)
                    {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        // Mute Voice -> only ScreenshareAudio (0.25 * 0.4 = 0.10) should be audible.
        bridge.send(RtcCommand::SetParticipantStreamMuted {
            participant_id: "@bob:localhost:8008:DEV1".to_owned(),
            stream: AudioTrackRole::Voice,
            muted: true,
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        while playback_rx.try_recv().is_ok() {}

        let voice_frame =
            RawAudioFrame::new_48khz(AudioChannels::Stereo, vec![0.4; 960 * 2], 0).unwrap();
        let share_frame =
            RawAudioFrame::new_48khz(AudioChannels::Stereo, vec![0.4; 960 * 2], 0).unwrap();
        v_tx.send_drop_oldest(voice_frame).unwrap();
        s_tx.send_drop_oldest(share_frame).unwrap();

        let mixed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(f) = playback_rx.recv().await {
                    let peak = f
                        .samples()
                        .iter()
                        .copied()
                        .map(f32::abs)
                        .fold(0.0, f32::max);
                    if peak > 0.01 {
                        break peak;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!((mixed - 0.10).abs() < 0.02, "expected ~0.10, got {mixed}");

        // Unmute Voice -> restores 0.5 gain (0.5 * 0.4 = 0.20) + ScreenshareAudio (0.10) = 0.30.
        bridge.send(RtcCommand::SetParticipantStreamMuted {
            participant_id: "@bob:localhost:8008:DEV1".to_owned(),
            stream: AudioTrackRole::Voice,
            muted: false,
        });
        tokio::time::sleep(Duration::from_millis(25)).await;
        while playback_rx.try_recv().is_ok() {}

        let voice_frame2 =
            RawAudioFrame::new_48khz(AudioChannels::Stereo, vec![0.4; 960 * 2], 10_000).unwrap();
        let share_frame2 =
            RawAudioFrame::new_48khz(AudioChannels::Stereo, vec![0.4; 960 * 2], 10_000).unwrap();
        v_tx.send_drop_oldest(voice_frame2).unwrap();
        s_tx.send_drop_oldest(share_frame2).unwrap();

        let unmuted_mixed = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(f) = playback_rx.recv().await {
                    let peak = f
                        .samples()
                        .iter()
                        .copied()
                        .map(f32::abs)
                        .fold(0.0, f32::max);
                    if peak > 0.01 {
                        break peak;
                    }
                }
            }
        })
        .await
        .unwrap();
        assert!(
            (unmuted_mixed - 0.30).abs() < 0.02,
            "expected ~0.30, got {unmuted_mixed}"
        );

        // Participant disconnects and rejoins with a new device_id -> override persists.
        tr_tx
            .send_async(TransportEvent::ParticipantDisconnected {
                participant_id: "@bob:localhost:8008:DEV1".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: "@bob:localhost:8008:DEV2".to_owned(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if let Some(bob2) = st.participants.get("@bob:localhost:8008:DEV2") {
                        assert_eq!(bob2.voice_gain, 0.5);
                        assert!(!bob2.voice_locally_muted);
                        assert_eq!(bob2.screenshare_audio_gain, 0.25);
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn republish_mic_track_race_keeps_frames_and_meter_alive_across_profile_switches_and_reconnect(
    ) {
        use crate::traits::NullAudioDevice;

        #[derive(Clone, Default)]
        struct RacyMicTransport {
            evt_tx: Arc<StdMutex<Option<flume::Sender<TransportEvent>>>>,
            published_profiles: Arc<StdMutex<Vec<VoiceProfile>>>,
            active_rx: Arc<tokio::sync::Mutex<Option<FrameReceiver<RawAudioFrame>>>>,
            muted_calls: Arc<StdMutex<Vec<bool>>>,
        }

        struct RacyMicSession {
            local_id: String,
            published_profiles: Arc<StdMutex<Vec<VoiceProfile>>>,
            active_rx: Arc<tokio::sync::Mutex<Option<FrameReceiver<RawAudioFrame>>>>,
            muted_calls: Arc<StdMutex<Vec<bool>>>,
        }

        impl RtcTransportSession for RacyMicSession {
            fn local_identity(&self) -> &str {
                &self.local_id
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _participant_identity: &'a str,
                _key_index: u8,
                _key: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _key_index: u8,
                _new_key: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                profile: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async move {
                    // Drop the previous FrameReceiver BEFORE yielding across .await, reproducing the exact
                    // LiveKit unpublish/republish race window where 10 ms frames continue arriving.
                    drop(self.active_rx.lock().await.take());
                    tokio::time::sleep(Duration::from_millis(35)).await;
                    let (tx, rx) = frame_channel(16);
                    *self.active_rx.lock().await = Some(rx);
                    self.published_profiles.lock().unwrap().push(profile);
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                muted: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async move {
                    self.muted_calls.lock().unwrap().push(muted);
                    Ok(())
                })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async move {
                    drop(self.active_rx.lock().await.take());
                    Ok(())
                })
            }
            fn publish_screenshare_video(
                &mut self,
                _spec: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _spec: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _topic: String,
                _payload: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }

        impl RtcTransport for RacyMicTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (tx, rx) = flume::bounded(32);
                *self.evt_tx.lock().unwrap() = Some(tx);
                Ok((
                    Box::new(RacyMicSession {
                        local_id: req.local_sfu_identity.clone(),
                        published_profiles: Arc::clone(&self.published_profiles),
                        active_rx: Arc::clone(&self.active_rx),
                        muted_calls: Arc::clone(&self.muted_calls),
                    }),
                    rx,
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "DEV1".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(RacyMicTransport::default());
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let (mic_tx, mic_rx) = frame_channel::<RawAudioFrame>(32);
        let producer_stop = Arc::new(AtomicBool::new(false));
        let producer_stop_bg = Arc::clone(&producer_stop);
        let producer_task = tokio::spawn(async move {
            let mut ts_us = 0u64;
            let mut tick = tokio::time::interval(Duration::from_millis(10));
            while !producer_stop_bg.load(Ordering::Acquire) {
                tick.tick().await;
                let frame =
                    RawAudioFrame::new_48khz(AudioChannels::Mono, vec![0.25_f32; 480], ts_us)
                        .unwrap();
                ts_us += 10_000;
                if mic_tx.send_drop_oldest(frame).is_err() {
                    break;
                }
            }
        });

        let mut opts =
            RtcActorOptions::with_screenshare(Arc::new(ChannelScreenshareProvider::default()));
        opts.override_mic_rx = Some(mic_rx);

        let actor_task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(NullAudioDevice),
            probe,
            opts,
        ));

        bridge.send(RtcCommand::SetVoiceInputMode(VoiceInputMode::OpenMic));
        bridge.send(RtcCommand::SetMicMeterStreaming(true));
        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        // 1. Balanced (default) -> StudioPure
        bridge.send(RtcCommand::SetVoiceProfile(VoiceProfile::StudioPure));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if tr.published_profiles.lock().unwrap().len() >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let studio_frame = {
            let guard = tr.active_rx.lock().await;
            let rx = guard.as_ref().expect("StudioPure FrameReceiver present");
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("StudioPure FrameReceiver must receive frames after switch")
                .expect("StudioPure FrameReceiver must stay open")
        };
        assert!(studio_frame.samples().iter().any(|&s| s.abs() > 0.1));

        // 2. StudioPure -> Balanced
        bridge.send(RtcCommand::SetVoiceProfile(VoiceProfile::Balanced));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if tr.published_profiles.lock().unwrap().len() >= 3 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let balanced_frame = {
            let guard = tr.active_rx.lock().await;
            let rx = guard.as_ref().expect("Balanced FrameReceiver present");
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("Balanced FrameReceiver must receive frames after switch")
                .expect("Balanced FrameReceiver must stay open")
        };
        assert!(balanced_frame.samples().iter().any(|&s| s.abs() > 0.1));

        // 3. Switch VoiceProfile while Reconnecting -> deferred until Reconnected without killing pump.
        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        tr_tx
            .send_async(TransportEvent::Reconnecting)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Reconnecting {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        bridge.send(RtcCommand::SetVoiceProfile(VoiceProfile::StudioPure));
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(
            tr.published_profiles.lock().unwrap().len(),
            3,
            "profile switch during Reconnecting must wait for Reconnected"
        );

        tr_tx.send_async(TransportEvent::Reconnected).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if tr.published_profiles.lock().unwrap().len() >= 4 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        let reconn_prof = tr.published_profiles.lock().unwrap()[3];
        assert_eq!(reconn_prof, VoiceProfile::StudioPure);
        let reconn_frame = {
            let guard = tr.active_rx.lock().await;
            let rx = guard.as_ref().expect("Reconnected FrameReceiver present");
            tokio::time::timeout(Duration::from_secs(1), rx.recv())
                .await
                .expect("FrameReceiver after Reconnected must receive frames")
                .expect("FrameReceiver after Reconnected must stay open")
        };
        assert!(reconn_frame.samples().iter().any(|&s| s.abs() > 0.1));

        // Verify MicLevelUpdated keeps arriving after all switches!
        while bridge.evt_rx.try_recv().is_ok() {}
        let saw_meter = tokio::time::timeout(Duration::from_secs(1), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if matches!(ev, RtcEvent::MicLevelUpdated { .. }) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(
            saw_meter,
            "MicLevelUpdated must remain alive after profile switches"
        );

        producer_stop.store(true, Ordering::Release);
        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), actor_task)
            .await
            .unwrap()
            .unwrap();
        let _ = producer_task.await;
    }

    #[tokio::test]
    async fn mid_call_audio_device_switch_rebinds_mic_and_playback_streams() {
        #[derive(Clone, Default)]
        struct RebindingAudioDevice {
            selected_input: Arc<StdMutex<Option<String>>>,
            selected_output: Arc<StdMutex<Option<String>>>,
            mic_senders: Arc<StdMutex<Vec<FrameSender<RawAudioFrame>>>>,
            playback_receivers: Arc<StdMutex<Vec<FrameReceiver<RawAudioFrame>>>>,
        }

        struct NoopStopper;
        impl crate::traits::AudioDeviceStopper for NoopStopper {
            fn signal_stop(&self) {}
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
        }

        impl LocalAudioDevice for RebindingAudioDevice {
            fn set_input_device(&self, device: Option<String>) {
                *lock_unpoisoned(&self.selected_input) = device;
            }
            fn set_output_device(&self, device: Option<String>) {
                *lock_unpoisoned(&self.selected_output) = device;
            }
            async fn start_mic_capture(
                &self,
                _channels: AudioChannels,
            ) -> Result<LocalMicSession, RtcError> {
                let (tx, rx) = frame_channel(16);
                lock_unpoisoned(&self.mic_senders).push(tx);
                Ok(LocalMicSession::new(rx, Box::new(NoopStopper)))
            }
            async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
                let (tx, rx) = frame_channel(16);
                lock_unpoisoned(&self.playback_receivers).push(rx);
                Ok(LocalPlaybackSession::new(tx, Box::new(NoopStopper)))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "DEV1".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(RebindingAudioDevice::default());
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let actor_task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::clone(&audio),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(ChannelScreenshareProvider::default())),
        ));

        bridge.send(RtcCommand::SetVoiceInputMode(VoiceInputMode::OpenMic));
        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::StateChanged(st) = ev {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap();

        assert_eq!(lock_unpoisoned(&audio.mic_senders).len(), 1);
        assert_eq!(lock_unpoisoned(&audio.playback_receivers).len(), 1);

        bridge.send(RtcCommand::SetAudioInputDevice(Some(
            "USB Studio Mic".to_owned(),
        )));
        bridge.send(RtcCommand::SetAudioOutputDevice(Some(
            "Reference DAC".to_owned(),
        )));

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if lock_unpoisoned(&audio.mic_senders).len() >= 2
                    && lock_unpoisoned(&audio.playback_receivers).len() >= 2
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();

        assert_eq!(
            lock_unpoisoned(&audio.selected_input).as_deref(),
            Some("USB Studio Mic")
        );
        assert_eq!(
            lock_unpoisoned(&audio.selected_output).as_deref(),
            Some("Reference DAC")
        );

        // Verify the newly rebound mic sender updates the mic meter and the newly rebound
        // playback receiver receives mixed audio from the mixer task.
        while bridge.evt_rx.try_recv().is_ok() {}
        let new_mic_tx = lock_unpoisoned(&audio.mic_senders)[1].clone();
        let mic_frame =
            RawAudioFrame::new_48khz(AudioChannels::Mono, vec![0.35_f32; 480], 0).unwrap();
        new_mic_tx.send_drop_oldest(mic_frame).unwrap();

        let saw_new_meter = tokio::time::timeout(Duration::from_secs(1), async {
            while let Ok(ev) = bridge.evt_rx.recv_async().await {
                if let RtcEvent::MicLevelUpdated { level, .. } = ev {
                    if level.rms_dbfs > -30.0 {
                        return true;
                    }
                }
            }
            false
        })
        .await
        .unwrap();
        assert!(
            saw_new_meter,
            "rebound mic capture must drive MicLevelUpdated"
        );

        let new_pb_rx = lock_unpoisoned(&audio.playback_receivers).pop().unwrap();
        let pb_frame = tokio::time::timeout(Duration::from_secs(1), new_pb_rx.recv())
            .await
            .expect("rebound playback stream must receive mixer frames");
        assert!(pb_frame.is_some());

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), actor_task)
            .await
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn call_member_renewal_refreshes_timestamps_for_calls_past_four_hours() {
        #[derive(Default)]
        struct RecordingSignalling {
            publishes: StdMutex<Vec<(String, Option<u64>, u64)>>,
            delayed_restarts: AtomicUsize,
        }

        impl MatrixRtcSignalling for RecordingSignalling {
            async fn local_identity(&self) -> Result<(String, String), RtcError> {
                Ok(("@alice:hs".to_owned(), "DEV1".to_owned()))
            }
            async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
                Ok(vec![])
            }
            async fn fetch_room_members(
                &self,
                _room_id: &str,
            ) -> Result<Vec<CallMemberRecord>, RtcError> {
                Ok(vec![])
            }
            async fn publish_membership(
                &self,
                room_id: &str,
                _foci_preferred: Vec<LivekitFocusSpec>,
                created_ts_ms: Option<u64>,
                expires_ms: u64,
            ) -> Result<(), RtcError> {
                self.publishes.lock().unwrap().push((
                    room_id.to_owned(),
                    created_ts_ms,
                    expires_ms,
                ));
                Ok(())
            }
            async fn clear_membership(&self, _room_id: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn schedule_delayed_leave(
                &self,
                _room_id: &str,
                _delay_ms: u64,
            ) -> Result<Option<String>, RtcError> {
                Ok(None)
            }
            async fn restart_delayed_leave(&self, _delay_id: &str) -> Result<(), RtcError> {
                self.delayed_restarts.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
            async fn cancel_delayed_leave(&self, _delay_id: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn request_openid_token(&self) -> Result<OpenIdTokenPayload, RtcError> {
                unreachable!()
            }
            async fn send_encrypted_call_keys(
                &self,
                _room_id: &str,
                _recipients: &[(String, String)],
                _payload: &EncryptionKeysPayload,
            ) -> Result<Vec<(String, String)>, RtcError> {
                Ok(vec![])
            }
            async fn subscribe_signalling_events(
                &self,
                _room_id: &str,
            ) -> Result<SignallingSubscription, RtcError> {
                let (_tx, rx) = flume::bounded(1);
                Ok(SignallingSubscription::new(rx, None))
            }
        }

        // Pure renewal helper keeps `created_ts` anchored while advancing `expires` cumulatively
        // past the MSC4140 30-minute TTL so Synapse never deduplicates the state PUT.
        let initial_ts = 1_700_000_000_000u64;
        let fifteen_mins_later = initial_ts + (MSC4140_MEMBERSHIP_EXPIRES_MS / 2);
        let (renewed_ts, renewed_expires) = next_membership_renewal_params(
            initial_ts,
            fifteen_mins_later,
            MSC4140_MEMBERSHIP_EXPIRES_MS,
        );
        assert_eq!(renewed_ts, initial_ts);
        assert_eq!(
            renewed_expires,
            MSC4140_MEMBERSHIP_EXPIRES_MS + (MSC4140_MEMBERSHIP_EXPIRES_MS / 2)
        );

        let record = CallMemberRecord {
            user_id: "@alice:hs".to_owned(),
            device_id: "DEV1".to_owned(),
            state_key: "_@alice:hs_DEV1_m.call".to_owned(),
            created_ts_ms: renewed_ts,
            expires_ms: renewed_expires,
            foci_preferred: vec![],
        };
        // 40 min after initial join (> 30 min initial expiry), renewed membership is still active.
        let forty_mins_after_join = initial_ts + MSC4140_MEMBERSHIP_EXPIRES_MS + 600_000;
        assert!(!record.is_expired(forty_mins_after_join));

        // Heartbeat task renews m.call.member both when delayed_leave_id is Some and None.
        let sig = Arc::new(RecordingSignalling::default());
        let focus = LivekitFocusSpec {
            alias: "!r:hs".to_owned(),
            service_url: "https://lk.example.org".to_owned(),
        };
        let handle = spawn_membership_heartbeat_task(
            Arc::clone(&sig),
            "!r:hs".to_owned(),
            focus,
            Some("delay-1".to_owned()),
            1_000,
            MSC4140_MEMBERSHIP_EXPIRES_MS,
            Duration::from_millis(10),
            Duration::from_millis(20),
        );

        tokio::time::timeout(Duration::from_secs(1), async {
            loop {
                if !sig.publishes.lock().unwrap().is_empty()
                    && sig.delayed_restarts.load(Ordering::SeqCst) > 0
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        handle.abort();
        let _ = handle.await;

        let publishes = sig.publishes.lock().unwrap();
        assert_eq!(publishes[0].0, "!r:hs");
        assert_eq!(publishes[0].1, Some(1_000));
        assert!(publishes[0].2 > MSC4140_MEMBERSHIP_EXPIRES_MS);
    }

    #[tokio::test]
    async fn actor_gates_livekit_e2ee_by_room_encryption_state() {
        #[derive(Clone)]
        struct ConfigurableEncryptionSignalling {
            encrypted: bool,
            sent_keys: Arc<StdMutex<usize>>,
        }
        impl MatrixRtcSignalling for ConfigurableEncryptionSignalling {
            async fn local_identity(&self) -> Result<(String, String), RtcError> {
                Ok(("@alice:localhost".to_owned(), "ADEV".to_owned()))
            }
            async fn is_room_encrypted(&self, _room_id: &str) -> Result<bool, RtcError> {
                Ok(self.encrypted)
            }
            async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
                Ok(vec![LivekitFocusSpec {
                    alias: "!room:localhost".to_owned(),
                    service_url: "http://127.0.0.1:8088".to_owned(),
                }])
            }
            async fn fetch_room_members(
                &self,
                _room_id: &str,
            ) -> Result<Vec<CallMemberRecord>, RtcError> {
                Ok(vec![CallMemberRecord {
                    user_id: "@bob:localhost".to_owned(),
                    device_id: "BDEV".to_owned(),
                    state_key: "_@bob:localhost_BDEV_m.call".to_owned(),
                    created_ts_ms: now_ms(),
                    expires_ms: 60_000,
                    foci_preferred: vec![],
                }])
            }
            async fn publish_membership(
                &self,
                _: &str,
                _: Vec<LivekitFocusSpec>,
                _: Option<u64>,
                _: u64,
            ) -> Result<(), RtcError> {
                Ok(())
            }
            async fn clear_membership(&self, _: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn schedule_delayed_leave(
                &self,
                _: &str,
                _: u64,
            ) -> Result<Option<String>, RtcError> {
                Ok(None)
            }
            async fn restart_delayed_leave(&self, _: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn cancel_delayed_leave(&self, _: &str) -> Result<(), RtcError> {
                Ok(())
            }
            async fn request_openid_token(&self) -> Result<OpenIdTokenPayload, RtcError> {
                Ok(OpenIdTokenPayload {
                    access_token: "tok".to_owned(),
                    token_type: "Bearer".to_owned(),
                    matrix_server_name: "localhost".to_owned(),
                    expires_in: 3600,
                })
            }
            async fn send_encrypted_call_keys(
                &self,
                _: &str,
                recipients: &[(String, String)],
                _: &EncryptionKeysPayload,
            ) -> Result<Vec<(String, String)>, RtcError> {
                *self.sent_keys.lock().unwrap() += recipients.len();
                Ok(vec![])
            }
            async fn subscribe_signalling_events(
                &self,
                _: &str,
            ) -> Result<SignallingSubscription, RtcError> {
                let (_tx, rx) = flume::bounded(8);
                Ok(SignallingSubscription::new(rx, None))
            }
        }

        struct RecordingSession {
            local_id: String,
            e2ee_enabled: bool,
        }
        impl RtcTransportSession for RecordingSession {
            fn local_identity(&self) -> &str {
                &self.local_id
            }
            fn is_e2ee_enabled(&self) -> bool {
                self.e2ee_enabled
            }
            fn is_data_encryption_enabled(&self) -> bool {
                self.e2ee_enabled
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, _rx) = frame_channel(4);
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }

        #[derive(Default)]
        struct RecordingTransport {
            connect_e2ee_flags: Arc<StdMutex<Vec<bool>>>,
        }
        impl RtcTransport for RecordingTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                self.connect_e2ee_flags
                    .lock()
                    .unwrap()
                    .push(req.enable_e2ee);
                let (_tx, rx) = flume::bounded(8);
                Ok((
                    Box::new(RecordingSession {
                        local_id: req.local_sfu_identity.clone(),
                        e2ee_enabled: req.enable_e2ee,
                    }),
                    rx,
                ))
            }
        }

        // Case 1: Unencrypted room -> LiveKit E2EE disabled, zero Olm key sends, [E2EE: OFF].
        let (bridge1, ep1) = create_rtc_bridge();
        let sig1 = Arc::new(ConfigurableEncryptionSignalling {
            encrypted: false,
            sent_keys: Arc::new(StdMutex::new(0)),
        });
        let tr1 = Arc::new(RecordingTransport::default());
        let task1 = tokio::spawn(run_rtc_actor(
            ep1,
            Arc::clone(&sig1),
            Arc::new(MockJwt),
            Arc::clone(&tr1),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(HardwareCapabilities {
                encoders: vec![software_fallback_encoder()],
                ..Default::default()
            })),
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));
        bridge1.send(RtcCommand::JoinCall {
            room_id: "!lobby:localhost".to_owned(),
        });
        let st1 = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge1.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break st;
                    }
                }
            }
        })
        .await
        .expect("unencrypted room connected");
        assert_eq!(*tr1.connect_e2ee_flags.lock().unwrap(), vec![false]);
        assert_eq!(*sig1.sent_keys.lock().unwrap(), 0);
        assert_eq!(st1.telemetry.e2ee_status, CallE2eeStatus::Unencrypted);
        bridge1.send(RtcCommand::LeaveCall);
        bridge1.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task1).await;

        // Case 2: Encrypted room -> LiveKit E2EE strictly enabled and Olm keys sent to peers.
        let (bridge2, ep2) = create_rtc_bridge();
        let sig2 = Arc::new(ConfigurableEncryptionSignalling {
            encrypted: true,
            sent_keys: Arc::new(StdMutex::new(0)),
        });
        let tr2 = Arc::new(RecordingTransport::default());
        let task2 = tokio::spawn(run_rtc_actor(
            ep2,
            Arc::clone(&sig2),
            Arc::new(MockJwt),
            Arc::clone(&tr2),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(HardwareCapabilities {
                encoders: vec![software_fallback_encoder()],
                ..Default::default()
            })),
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));
        bridge2.send(RtcCommand::JoinCall {
            room_id: "!secret:localhost".to_owned(),
        });
        let st2 = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge2.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break st;
                    }
                }
            }
        })
        .await
        .expect("encrypted room connected");
        assert_eq!(*tr2.connect_e2ee_flags.lock().unwrap(), vec![true]);
        assert_eq!(*sig2.sent_keys.lock().unwrap(), 1);
        assert_ne!(st2.telemetry.e2ee_status, CallE2eeStatus::Unencrypted);
        bridge2.send(RtcCommand::LeaveCall);
        bridge2.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task2).await;
    }

    #[tokio::test]
    async fn actor_buffers_early_olm_key_until_peer_join_and_distributes_local_key_in_element_call_schema(
    ) {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost".to_owned(),
            device_id: "bzkkkyEsqF".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        let room_id = "!VyZAjaES2lI_UttQJ0PRqPt9poFKdpSsUlIglQZv82E";
        bridge.send(RtcCommand::JoinCall {
            room_id: room_id.to_owned(),
        });
        for _ in 0..20 {
            if let Ok(RtcEvent::StateChanged(st)) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if st.connection == CallConnectionState::Connected {
                    break;
                }
            }
        }

        let sig_sub_tx = sig.sub_tx.lock().unwrap().clone().unwrap();
        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();

        // Parse an exact Element Web `io.element.call.encryption_keys` wire payload from Bob.
        let bob_raw_key = [0x99u8; 32];
        let bob_key_b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, bob_raw_key);
        let element_wire = serde_json::json!({
            "room_id": room_id,
            "member_id": "@bob:localhost:LTf4g1Mn1I",
            "member": {
                "id": "@bob:localhost:LTf4g1Mn1I",
                "claimed_device_id": "LTf4g1Mn1I"
            },
            "media_key": { "index": 0, "key": bob_key_b64 },
            "keys": { "index": 0, "key": bob_key_b64 }
        });
        let (bob_payload, explicit_dev) =
            EncryptionKeysPayload::parse_wire_json(&element_wire).expect("parse Element Web wire");
        assert_eq!(explicit_dev.as_deref(), Some("LTf4g1Mn1I"));

        // 1. Bob's Olm-verified key arrives BEFORE Bob's `MembersSnapshot` or `ParticipantConnected`.
        sig_sub_tx
            .send_async(SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@bob:localhost".to_owned(),
                payload: bob_payload,
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(40)).await;

        // Hard security invariant: unconfirmed keys MUST NOT be installed before membership/SFU confirmation.
        assert!(
            tr.installed_keys.lock().unwrap().is_empty(),
            "key must remain uninstalled until peer membership/SFU presence is confirmed"
        );

        // 2. Bob joins via `MembersSnapshot` + LiveKit `ParticipantConnected`.
        sig_sub_tx
            .send_async(SignallingEvent::MembersSnapshot {
                room_id: room_id.to_owned(),
                members: vec![
                    CallMemberRecord {
                        user_id: "@alice:localhost".to_owned(),
                        device_id: "bzkkkyEsqF".to_owned(),
                        state_key: "_@alice:localhost_bzkkkyEsqF_m.call".to_owned(),
                        created_ts_ms: now_ms(),
                        expires_ms: 60_000,
                        foci_preferred: vec![],
                    },
                    CallMemberRecord {
                        user_id: "@bob:localhost".to_owned(),
                        device_id: "LTf4g1Mn1I".to_owned(),
                        state_key: "_@bob:localhost_LTf4g1Mn1I_m.call".to_owned(),
                        created_ts_ms: now_ms(),
                        expires_ms: 60_000,
                        foci_preferred: vec![],
                    },
                ],
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: "@bob:localhost:LTf4g1Mn1I".to_owned(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();

        // Wait for E2EE status to reach Locked with 1 verified peer AND LiveKit participant attached.
        let locked = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if matches!(
                        st.telemetry.e2ee_status,
                        CallE2eeStatus::Locked {
                            peers_verified: 1,
                            ..
                        }
                    ) && st.participants.contains_key("@bob:localhost:LTf4g1Mn1I")
                    {
                        break st;
                    }
                }
            }
        })
        .await
        .expect("E2EE must transition to Locked once Bob joins and early key promotes");
        assert!(locked
            .participants
            .contains_key("@bob:localhost:LTf4g1Mn1I"));

        // Verify Bob's buffered key was promoted and installed onto `@bob:localhost:LTf4g1Mn1I` at index 0.
        {
            let installed = tr.installed_keys.lock().unwrap();
            assert!(
                installed
                    .iter()
                    .any(|(pid, idx)| pid == "@bob:localhost:LTf4g1Mn1I" && *idx == 0),
                "expected promoted Bob key on @bob:localhost:LTf4g1Mn1I, got {installed:?}"
            );
        }

        // Verify Ratrix sent Alice's local key to Bob on peer join (1 send if SFU connects first,
        // or 2 sends if pre-SFU `MembersSnapshot` is followed by `ParticipantConnected` healing
        // pre-SFU to-device races), and its Element Call wire JSON is valid.
        {
            let sent = sig.sent_keys.lock().unwrap();
            assert!(
                !sent.is_empty() && sent.len() <= 2,
                "expected 1 or 2 local key deliveries to Bob, got {}",
                sent.len()
            );
            for entry in sent.iter() {
                assert_eq!(entry.0, room_id);
                assert_eq!(
                    entry.1,
                    vec![("@bob:localhost".to_owned(), "LTf4g1Mn1I".to_owned())]
                );
                assert_eq!(entry.2, 0);
            }
        }
        {
            let payloads = sig.sent_payloads.lock().unwrap();
            assert!(!payloads.is_empty() && payloads.len() <= 2);
            let wire_str = payloads[0]
                .to_element_call_wire_json("@alice:localhost")
                .expect("serialize outbound Element Call JSON");
            let wire_val: serde_json::Value = serde_json::from_str(&wire_str).unwrap();
            assert_eq!(wire_val["room_id"], room_id);
            assert_eq!(wire_val["member_id"], "@alice:localhost:bzkkkyEsqF");
            assert_eq!(wire_val["member"]["claimed_device_id"], "bzkkkyEsqF");
            assert!(wire_val["media_key"].is_object());
            assert!(wire_val["keys"].is_object());
            assert_eq!(wire_val["media_key"]["index"], 0);
        }

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_auto_yields_and_surfaces_notice_when_newer_same_user_other_device_joins() {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let jwt = Arc::new(MockJwt);
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(crate::traits::NullAudioDevice);
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            jwt,
            Arc::clone(&tr),
            audio,
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        let room_id = "!r:localhost:8008";
        bridge.send(RtcCommand::JoinCall {
            room_id: room_id.to_owned(),
        });

        let mut connected = false;
        for _ in 0..20 {
            if let Ok(RtcEvent::StateChanged(st)) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if st.connection == CallConnectionState::Connected {
                    connected = true;
                    break;
                }
            }
        }
        assert!(connected);
        assert_eq!(sig.published.load(Ordering::SeqCst), 1);

        let sig_sub_tx = sig.sub_tx.lock().unwrap().clone().unwrap();
        let now = now_ms();
        sig_sub_tx
            .send_async(SignallingEvent::MembersSnapshot {
                room_id: room_id.to_owned(),
                members: vec![
                    CallMemberRecord {
                        user_id: "@alice:localhost:8008".to_owned(),
                        device_id: "ADEV".to_owned(),
                        state_key: "_@alice:localhost:8008_ADEV_m.call".to_owned(),
                        created_ts_ms: now,
                        expires_ms: 60_000,
                        foci_preferred: vec![],
                    },
                    CallMemberRecord {
                        user_id: "@alice:localhost:8008".to_owned(),
                        device_id: "DEV_B".to_owned(),
                        state_key: "_@alice:localhost:8008_DEV_B_m.call".to_owned(),
                        created_ts_ms: now + 5_000,
                        expires_ms: 60_000,
                        foci_preferred: vec![],
                    },
                ],
            })
            .await
            .unwrap();

        let yielded_state = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Idle
                        && st.call_notice.as_deref() == Some(CALL_MOVED_TO_OTHER_DEVICE_NOTICE)
                    {
                        break st;
                    }
                }
            }
        })
        .await
        .expect("actor must auto-yield and surface notice when newer same-user device joins");

        assert_eq!(yielded_state.connection, CallConnectionState::Idle);
        assert!(yielded_state.active_room_id.is_none());
        assert_eq!(
            yielded_state.call_notice.as_deref(),
            Some("Call moved to another device")
        );
        assert!(tr.disconnected.load(Ordering::SeqCst));
        assert_eq!(sig.cleared.load(Ordering::SeqCst), 1);

        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_ignores_own_device_renewals_expired_and_older_other_device_memberships() {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let jwt = Arc::new(MockJwt);
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(crate::traits::NullAudioDevice);
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            jwt,
            Arc::clone(&tr),
            audio,
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        let room_id = "!r:localhost:8008";
        bridge.send(RtcCommand::JoinCall {
            room_id: room_id.to_owned(),
        });

        let mut connected = false;
        for _ in 0..20 {
            if let Ok(RtcEvent::StateChanged(st)) =
                tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async())
                    .await
                    .unwrap()
            {
                if st.connection == CallConnectionState::Connected {
                    connected = true;
                    break;
                }
            }
        }
        assert!(connected);

        let sig_sub_tx = sig.sub_tx.lock().unwrap().clone().unwrap();
        let now = now_ms();
        sig_sub_tx
            .send_async(SignallingEvent::MembersSnapshot {
                room_id: room_id.to_owned(),
                members: vec![
                    // Own device TTL renewal with newer timestamp.
                    CallMemberRecord {
                        user_id: "@alice:localhost:8008".to_owned(),
                        device_id: "ADEV".to_owned(),
                        state_key: "_@alice:localhost:8008_ADEV_m.call".to_owned(),
                        created_ts_ms: now + 10_000,
                        expires_ms: 60_000,
                        foci_preferred: vec![],
                    },
                    // Expired membership from another device.
                    CallMemberRecord {
                        user_id: "@alice:localhost:8008".to_owned(),
                        device_id: "DEV_EXPIRED".to_owned(),
                        state_key: "_@alice:localhost:8008_DEV_EXPIRED_m.call".to_owned(),
                        created_ts_ms: now.saturating_sub(120_000),
                        expires_ms: 1_000,
                        foci_preferred: vec![],
                    },
                    // Non-expired membership from another device, but strictly older than our join.
                    CallMemberRecord {
                        user_id: "@alice:localhost:8008".to_owned(),
                        device_id: "DEV_OLDER".to_owned(),
                        state_key: "_@alice:localhost:8008_DEV_OLDER_m.call".to_owned(),
                        created_ts_ms: now.saturating_sub(5_000),
                        expires_ms: 600_000,
                        foci_preferred: vec![],
                    },
                ],
            })
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!tr.disconnected.load(Ordering::SeqCst));
        assert_eq!(sig.cleared.load(Ordering::SeqCst), 0);

        while let Ok(ev) = bridge.evt_rx.try_recv() {
            match ev {
                RtcEvent::StateChanged(st) => {
                    assert_eq!(st.connection, CallConnectionState::Connected);
                    assert!(st.call_notice.is_none());
                }
                RtcEvent::CallNotice { .. } => {
                    panic!("own renewals, expired, and older memberships must not emit CallNotice");
                }
                _ => {}
            }
        }

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_warns_before_joining_active_other_device_and_allows_explicit_force_takeover() {
        let (bridge, endpoints) = create_rtc_bridge();
        let other_ts = now_ms().saturating_sub(1_000);
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            initial_members: Arc::new(StdMutex::new(vec![CallMemberRecord {
                user_id: "@alice:localhost:8008".to_owned(),
                device_id: "OTHER_DEV".to_owned(),
                state_key: "_@alice:localhost:8008_OTHER_DEV_m.call".to_owned(),
                created_ts_ms: other_ts,
                expires_ms: 600_000,
                foci_preferred: vec![LivekitFocusSpec {
                    alias: "!r:localhost:8008".to_owned(),
                    service_url: "http://localhost:8080".to_owned(),
                }],
            }])),
            ..Default::default()
        });
        let jwt = Arc::new(MockJwt);
        let tr = Arc::new(MockTransport::default());
        let audio = Arc::new(crate::traits::NullAudioDevice);
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            jwt,
            Arc::clone(&tr),
            audio,
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        let room_id = "!r:localhost:8008";
        bridge.send(RtcCommand::JoinCall {
            room_id: room_id.to_owned(),
        });

        let prompt_state = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Idle
                        && st.pending_takeover_prompt.is_some()
                    {
                        break st;
                    }
                }
            }
        })
        .await
        .expect("JoinCall must surface takeover warning instead of silently connecting");

        let prompt = prompt_state.pending_takeover_prompt.as_ref().unwrap();
        assert_eq!(prompt.room_id, room_id);
        assert_eq!(prompt.other_device_ids, vec!["OTHER_DEV".to_owned()]);
        assert_eq!(
            prompt.message,
            "Your account is already in this call on another device."
        );
        assert_eq!(sig.published.load(Ordering::SeqCst), 0);
        assert!(tr.evt_tx.lock().unwrap().is_none());

        // Explicit ForceJoinCall proceeds with takeover.
        bridge.send(RtcCommand::ForceJoinCall {
            room_id: room_id.to_owned(),
        });

        let connected_state = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break st;
                    }
                }
            }
        })
        .await
        .expect("ForceJoinCall must connect cleanly");

        assert!(connected_state.pending_takeover_prompt.is_none());
        assert_eq!(sig.published.load(Ordering::SeqCst), 1);

        // Pre-existing OTHER_DEV snapshot must not cause a ping-pong yield.
        let sig_sub_tx = sig.sub_tx.lock().unwrap().clone().unwrap();
        sig_sub_tx
            .send_async(SignallingEvent::MembersSnapshot {
                room_id: room_id.to_owned(),
                members: vec![CallMemberRecord {
                    user_id: "@alice:localhost:8008".to_owned(),
                    device_id: "OTHER_DEV".to_owned(),
                    state_key: "_@alice:localhost:8008_OTHER_DEV_m.call".to_owned(),
                    created_ts_ms: other_ts,
                    expires_ms: 600_000,
                    foci_preferred: vec![],
                }],
            })
            .await
            .unwrap();

        tokio::time::sleep(Duration::from_millis(60)).await;
        assert!(!tr.disconnected.load(Ordering::SeqCst));
        assert_eq!(sig.cleared.load(Ordering::SeqCst), 0);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_screenshare_hw_publish_failure_falls_back_to_software_and_updates_state() {
        use ratrix_media::{EncoderBackend, EncoderCapability, GpuClass, VideoCodec};

        #[derive(Default)]
        struct HwFailTransport {
            published_backends: Arc<StdMutex<Vec<EncoderBackend>>>,
            unpublishes: Arc<AtomicUsize>,
        }
        struct HwFailSession {
            local_id: String,
            published_backends: Arc<StdMutex<Vec<EncoderBackend>>>,
            unpublishes: Arc<AtomicUsize>,
        }
        impl RtcTransport for HwFailTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (_tx, rx) = flume::bounded(16);
                Ok((
                    Box::new(HwFailSession {
                        local_id: req.local_sfu_identity.clone(),
                        published_backends: Arc::clone(&self.published_backends),
                        unpublishes: Arc::clone(&self.unpublishes),
                    }),
                    rx,
                ))
            }
        }
        impl RtcTransportSession for HwFailSession {
            fn local_identity(&self) -> &str {
                &self.local_id
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, _rx) = frame_channel(8);
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                spec: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                let backend = spec.plan.selected_encoder.backend;
                self.published_backends.lock().unwrap().push(backend);
                Box::pin(async move {
                    if backend == EncoderBackend::Nvenc {
                        Err(RtcError::Transport(
                            "NVENC session limit exceeded".to_owned(),
                        ))
                    } else {
                        Ok(())
                    }
                })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                self.unpublishes.fetch_add(1, Ordering::SeqCst);
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct DummyCaptureProvider {
            _keep_tx: Arc<StdMutex<Vec<FrameSender<RawVideoFrame>>>>,
        }
        impl ScreenshareCaptureProvider for DummyCaptureProvider {
            async fn start_capture(
                &self,
                _plan: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                let (vtx, vrx) = frame_channel(4);
                self._keep_tx.lock().unwrap().push(vtx);
                Ok(CapturedScreenshareStreams::new(vrx, None, None))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(HwFailTransport::default());
        let provider = Arc::new(DummyCaptureProvider {
            _keep_tx: Arc::new(StdMutex::new(Vec::new())),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![
                EncoderCapability {
                    backend: EncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(GpuClass::Discrete),
                    supported_codecs: vec![VideoCodec::H264],
                    vram_fps_tradeoff: "hw".to_owned(),
                    is_hardware: true,
                    available: true,
                },
                software_fallback_encoder(),
            ],
            ..Default::default()
        };

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(provider),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .expect("connected");

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            codec: VideoCodec::H264,
            preferred_backend: Some(EncoderBackend::Nvenc),
            include_system_audio: false,
            ..Default::default()
        }));

        let final_state = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if let Some(plan) = st.active_screenshare.as_ref() {
                        if plan.selected_encoder.backend == EncoderBackend::Software
                            && plan.fallback_reason.is_some()
                        {
                            break st;
                        }
                    }
                }
            }
        })
        .await
        .expect("screenshare must fall back to Software and update RtcState");

        let plan = final_state.active_screenshare.as_ref().unwrap();
        assert_eq!(plan.selected_encoder.backend, EncoderBackend::Software);
        assert!(plan
            .fallback_reason
            .as_deref()
            .unwrap()
            .contains("NVENC session limit exceeded"));
        assert_eq!(
            *tr.published_backends.lock().unwrap(),
            vec![EncoderBackend::Nvenc, EncoderBackend::Software]
        );
        assert!(tr.unpublishes.load(Ordering::SeqCst) >= 1);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_late_joiner_receives_screenshare_refresh_and_reconnected_e2ee_key() {
        #[derive(Default)]
        struct RefreshTrackingTransport {
            evt_tx: Arc<StdMutex<Option<flume::Sender<TransportEvent>>>>,
            refreshes: Arc<AtomicUsize>,
        }
        struct RefreshTrackingSession {
            local_id: String,
            refreshes: Arc<AtomicUsize>,
        }
        impl RtcTransport for RefreshTrackingTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (tx, rx) = flume::bounded(32);
                *self.evt_tx.lock().unwrap() = Some(tx);
                Ok((
                    Box::new(RefreshTrackingSession {
                        local_id: req.local_sfu_identity.clone(),
                        refreshes: Arc::clone(&self.refreshes),
                    }),
                    rx,
                ))
            }
        }
        impl RtcTransportSession for RefreshTrackingSession {
            fn local_identity(&self) -> &str {
                &self.local_id
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async {
                    let (tx, _rx) = frame_channel(8);
                    Ok(tx)
                })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn trigger_screenshare_keyframe_refresh(&self) {
                self.refreshes.fetch_add(1, Ordering::SeqCst);
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct LiveCaptureProvider {
            txs: Arc<StdMutex<Vec<FrameSender<RawVideoFrame>>>>,
        }
        impl ScreenshareCaptureProvider for LiveCaptureProvider {
            async fn start_capture(
                &self,
                _: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                let (vtx, vrx) = frame_channel(4);
                self.txs.lock().unwrap().push(vtx);
                Ok(CapturedScreenshareStreams::new(vrx, None, None))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(RefreshTrackingTransport::default());
        let provider = Arc::new(LiveCaptureProvider {
            txs: Arc::new(StdMutex::new(Vec::new())),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(provider),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .expect("connected");

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::LocalScreensharePreviewAttached { .. }) =
                    bridge.evt_rx.recv_async().await
                {
                    break;
                }
            }
        })
        .await
        .expect("screenshare active");

        // Late joiner @bob:localhost:8008:BDEV connects to SFU while screenshare is active.
        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(tr.refreshes.load(Ordering::SeqCst), 1);
        let sent_after_first_join = sig.sent_keys.lock().unwrap().len();
        assert!(
            sent_after_first_join >= 1,
            "late joiner must receive local E2EE key"
        );

        // Bob disconnects and reconnects with the SAME device ID (e.g., Element Web reload):
        // Ratrix must invalidate delivery and re-send the local key + trigger another refresh.
        tr_tx
            .send_async(TransportEvent::ParticipantDisconnected {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;

        assert_eq!(tr.refreshes.load(Ordering::SeqCst), 2);
        assert!(
            sig.sent_keys.lock().unwrap().len() > sent_after_first_join,
            "reconnected same-device peer must receive our active E2EE key again"
        );

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_screenshare_stop_restart_and_external_portal_end_reset_state_cleanly() {
        struct CountingStopper(Arc<AtomicUsize>);
        impl ScreenshareCaptureStopper for CountingStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let c = Arc::clone(&self.0);
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                })
            }
        }
        struct RestartCaptureProvider {
            starts: Arc<AtomicUsize>,
            stops: Arc<AtomicUsize>,
            active_tx: Arc<StdMutex<Option<FrameSender<RawVideoFrame>>>>,
        }
        impl ScreenshareCaptureProvider for RestartCaptureProvider {
            async fn start_capture(
                &self,
                _: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                self.starts.fetch_add(1, Ordering::SeqCst);
                let (vtx, vrx) = frame_channel(4);
                *self.active_tx.lock().unwrap() = Some(vtx);
                Ok(CapturedScreenshareStreams::new(
                    vrx,
                    None,
                    Some(Box::new(CountingStopper(Arc::clone(&self.stops)))),
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let provider = Arc::new(RestartCaptureProvider {
            starts: Arc::new(AtomicUsize::new(0)),
            stops: Arc::new(AtomicUsize::new(0)),
            active_tx: Arc::new(StdMutex::new(None)),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            tr,
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(Arc::clone(&provider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .expect("connected");

        // Cycle 1: Start -> explicit StopScreenshare.
        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::LocalScreensharePreviewAttached { .. }) =
                    bridge.evt_rx.recv_async().await
                {
                    break;
                }
            }
        })
        .await
        .expect("cycle 1 attached");
        assert_eq!(provider.starts.load(Ordering::SeqCst), 1);

        bridge.send(RtcCommand::StopScreenshare);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::LocalScreensharePreviewDetached) =
                    bridge.evt_rx.recv_async().await
                {
                    break;
                }
            }
        })
        .await
        .expect("cycle 1 detached");
        assert_eq!(provider.stops.load(Ordering::SeqCst), 1);

        // Cycle 2: Immediate restart -> simulate external portal/KDE "Stop sharing" closing channel.
        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::LocalScreensharePreviewAttached { .. }) =
                    bridge.evt_rx.recv_async().await
                {
                    break;
                }
            }
        })
        .await
        .expect("cycle 2 attached");
        assert_eq!(provider.starts.load(Ordering::SeqCst), 2);

        // External portal stop drops the video frame sender.
        provider.active_tx.lock().unwrap().take();
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut saw_detached = false;
            let mut saw_cleared_state = false;
            while !(saw_detached && saw_cleared_state) {
                match bridge.evt_rx.recv_async().await.unwrap() {
                    RtcEvent::LocalScreensharePreviewDetached => saw_detached = true,
                    RtcEvent::StateChanged(st) if st.active_screenshare.is_none() => {
                        saw_cleared_state = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("external portal end must clear state and detach local preview");
        assert_eq!(provider.stops.load(Ordering::SeqCst), 2);

        // Cycle 3: Immediate re-publish after external portal stop succeeds cleanly.
        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: false,
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::LocalScreensharePreviewAttached { .. }) =
                    bridge.evt_rx.recv_async().await
                {
                    break;
                }
            }
        })
        .await
        .expect("cycle 3 re-publish after external stop");
        assert_eq!(provider.starts.load(Ordering::SeqCst), 3);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_remote_screenshare_subscribe_unsubscribe_and_abrupt_disconnect_detach_cleanly() {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .expect("connected");

        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        let bob = "@bob:localhost:8008:BDEV".to_owned();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: bob.clone(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();

        let (_tx1, rx1) = frame_channel::<RawVideoFrame>(2);
        let (_tx2, rx2) = frame_channel::<RawVideoFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_1".to_owned(),
                frames: rx1,
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_2".to_owned(),
                frames: rx2,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            let mut attached = Vec::new();
            while attached.len() < 2 {
                if let Ok(RtcEvent::RemoteVideoTrackAttached {
                    participant_id,
                    track_id,
                    ..
                }) = bridge.evt_rx.recv_async().await
                {
                    assert_eq!(participant_id, bob);
                    attached.push(track_id);
                }
            }
            assert_eq!(attached, vec!["TR_1".to_owned(), "TR_2".to_owned()]);
        })
        .await
        .expect("both remote video tracks attached");

        // Unsubscribing TR_1 detaches TR_1 while keeping has_screenshare_video == true for TR_2.
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackUnsubscribed {
                participant_id: bob.clone(),
                track_id: "TR_1".to_owned(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::RemoteVideoTrackDetached {
                    participant_id,
                    track_id,
                }) = bridge.evt_rx.recv_async().await
                {
                    assert_eq!(participant_id, bob);
                    assert_eq!(track_id, "TR_1");
                    break;
                }
            }
        })
        .await
        .expect("TR_1 detached");

        // Abrupt ParticipantDisconnected without TrackUnsubscribed for TR_2 MUST still emit
        // RemoteVideoTrackDetached(TR_2) and remove the participant from state.
        tr_tx
            .send_async(TransportEvent::ParticipantDisconnected {
                participant_id: bob.clone(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut saw_detached_tr2 = false;
            let mut saw_bob_removed = false;
            while !(saw_detached_tr2 && saw_bob_removed) {
                match bridge.evt_rx.recv_async().await.unwrap() {
                    RtcEvent::RemoteVideoTrackDetached {
                        participant_id,
                        track_id,
                    } if participant_id == bob && track_id == "TR_2" => {
                        saw_detached_tr2 = true;
                    }
                    RtcEvent::StateChanged(st) if !st.participants.contains_key(&bob) => {
                        saw_bob_removed = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("abrupt disconnect must detach remaining remote video track TR_2");

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_stop_watching_resubscribe_late_join_and_new_sid_lifecycle() {
        type SubCallLog = Arc<StdMutex<Vec<(String, String, bool)>>>;

        struct SubTrackingSession {
            local_id: String,
            calls: SubCallLog,
            evt_tx: flume::Sender<TransportEvent>,
        }

        impl RtcTransportSession for SubTrackingSession {
            fn local_identity(&self) -> &str {
                &self.local_id
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _participant_identity: &'a str,
                _key_index: u8,
                _key: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _key_index: u8,
                _new_key: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _profile: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                let (tx, _rx) = frame_channel::<RawAudioFrame>(4);
                Box::pin(async move { Ok(tx) })
            }
            fn set_microphone_muted(
                &mut self,
                _muted: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _spec: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _spec: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn set_remote_track_subscribed<'a>(
                &'a self,
                participant_id: &'a str,
                track_id: &'a str,
                subscribed: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                self.calls.lock().unwrap().push((
                    participant_id.to_owned(),
                    track_id.to_owned(),
                    subscribed,
                ));
                let tx = self.evt_tx.clone();
                let pid = participant_id.to_owned();
                let tid = track_id.to_owned();
                Box::pin(async move {
                    if subscribed {
                        if tid.contains("SAUD") {
                            let (_ftx, frx) = frame_channel::<RawAudioFrame>(2);
                            let _ = tx
                                .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                                    participant_id: pid,
                                    track_id: tid,
                                    role: AudioTrackRole::ScreenShareAudio,
                                    frames: frx,
                                })
                                .await;
                        } else {
                            let (_ftx, frx) = frame_channel::<RawVideoFrame>(2);
                            let _ = tx
                                .send_async(TransportEvent::RemoteVideoTrackSubscribed {
                                    participant_id: pid,
                                    track_id: tid,
                                    frames: frx,
                                })
                                .await;
                        }
                    } else if tid.contains("SAUD") {
                        let _ = tx
                            .send_async(TransportEvent::RemoteAudioTrackUnsubscribed {
                                participant_id: pid,
                                track_id: tid,
                                role: AudioTrackRole::ScreenShareAudio,
                            })
                            .await;
                    } else {
                        let _ = tx
                            .send_async(TransportEvent::RemoteVideoTrackUnsubscribed {
                                participant_id: pid,
                                track_id: tid,
                            })
                            .await;
                    }
                    Ok(())
                })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _topic: String,
                _payload: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }

        struct SubTrackingTransport {
            calls: SubCallLog,
            evt_tx: StdMutex<Option<flume::Sender<TransportEvent>>>,
        }

        impl RtcTransport for SubTrackingTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (tx, rx) = flume::bounded(32);
                *self.evt_tx.lock().unwrap() = Some(tx.clone());
                Ok((
                    Box::new(SubTrackingSession {
                        local_id: req.local_sfu_identity.clone(),
                        calls: Arc::clone(&self.calls),
                        evt_tx: tx,
                    }),
                    rx,
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let calls: SubCallLog = Arc::new(StdMutex::new(Vec::new()));
        let tr = Arc::new(SubTrackingTransport {
            calls: Arc::clone(&calls),
            evt_tx: StdMutex::new(None),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(
                bridge.evt_rx.recv_async().await,
                Ok(RtcEvent::StateChanged(st)) if st.connection == CallConnectionState::Connected
            ) {}
        })
        .await
        .expect("connected");

        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        let bob = "@bob:localhost:8008:BDEV".to_owned();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: bob.clone(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();

        // Attach normal voice mic + late-join screenshare audio + late-join video (no prior Published).
        let (_mtx, mrx) = frame_channel::<RawAudioFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_MIC".to_owned(),
                role: AudioTrackRole::Voice,
                frames: mrx,
            })
            .await
            .unwrap();
        let (_atx, arx) = frame_channel::<RawAudioFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_SAUD".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
                frames: arx,
            })
            .await
            .unwrap();
        let (_vtx1, vrx1) = frame_channel::<RawVideoFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_VID_1".to_owned(),
                frames: vrx1,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if let Some(p) = st.participants.get(&bob) {
                        if p.has_screenshare_video
                            && p.screenshare_video_subscribed
                            && p.screenshare_video_track_ids == vec!["TR_VID_1".to_owned()]
                            && p.has_screenshare_audio
                            && p.screenshare_audio_subscribed
                            && p.screenshare_audio_track_ids == vec!["TR_SAUD".to_owned()]
                        {
                            break;
                        }
                    }
                }
            }
        })
        .await
        .expect("late-join state populated");

        // 1. Stop Watching unsubscribes BOTH video and ScreenShareAudio while leaving Voice untouched.
        bridge.send(RtcCommand::SetRemoteScreenshareWatching {
            participant_id: bob.clone(),
            video_track_id: "TR_VID_1".to_owned(),
            subscribed: false,
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut saw_detached = false;
            let mut saw_stopped_state = false;
            while !(saw_detached && saw_stopped_state) {
                match bridge.evt_rx.recv_async().await.unwrap() {
                    RtcEvent::RemoteVideoTrackDetached {
                        participant_id,
                        track_id,
                    } if participant_id == bob && track_id == "TR_VID_1" => {
                        saw_detached = true;
                    }
                    RtcEvent::StateChanged(st) => {
                        if let Some(p) = st.participants.get(&bob) {
                            if p.has_screenshare_video
                                && !p.screenshare_video_subscribed
                                && p.screenshare_video_track_ids == vec!["TR_VID_1".to_owned()]
                                && p.has_screenshare_audio
                                && !p.screenshare_audio_subscribed
                                && p.screenshare_audio_track_ids == vec!["TR_SAUD".to_owned()]
                            {
                                saw_stopped_state = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect(
            "stop watching unsubscribes both video and screenshare audio while keeping metadata",
        );

        // Race guard: stale RemoteAudioTrackSubscribed while suppressed must re-unsubscribe instead of re-attaching.
        let calls_before_race = calls.lock().unwrap().len();
        let (_atx_race, arx_race) = frame_channel::<RawAudioFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_SAUD".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
                frames: arx_race,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.lock().unwrap().len() <= calls_before_race {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("suppressed screenshare audio race triggers re-unsubscribe");
        assert_eq!(
            calls.lock().unwrap().last().cloned(),
            Some((bob.clone(), "TR_SAUD".to_owned(), false))
        );

        // 2. Re-subscribing clears suppression and restores BOTH video and screenshare audio.
        bridge.send(RtcCommand::SetRemoteScreenshareWatching {
            participant_id: bob.clone(),
            video_track_id: "TR_VID_1".to_owned(),
            subscribed: true,
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut saw_attached = false;
            let mut saw_resumed = false;
            while !(saw_attached && saw_resumed) {
                match bridge.evt_rx.recv_async().await.unwrap() {
                    RtcEvent::RemoteVideoTrackAttached {
                        participant_id,
                        track_id,
                        ..
                    } if participant_id == bob && track_id == "TR_VID_1" => {
                        saw_attached = true;
                    }
                    RtcEvent::StateChanged(st) => {
                        if let Some(p) = st.participants.get(&bob) {
                            if p.has_screenshare_video
                                && p.screenshare_video_subscribed
                                && p.has_screenshare_audio
                                && p.screenshare_audio_subscribed
                            {
                                saw_resumed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("resubscribe restores both video and screenshare audio");

        // 3. Stop Watching again, then sharer unpublishes TR_VID_1 + TR_SAUD and starts TR_VID_2 + TR_SAUD_2.
        bridge.send(RtcCommand::SetRemoteScreenshareWatching {
            participant_id: bob.clone(),
            video_track_id: "TR_VID_1".to_owned(),
            subscribed: false,
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(
                bridge.evt_rx.recv_async().await,
                Ok(RtcEvent::RemoteVideoTrackDetached { ref participant_id, ref track_id })
                    if participant_id == &bob && track_id == "TR_VID_1"
            ) {}
        })
        .await
        .expect("TR_VID_1 detached again");

        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackUnpublished {
                participant_id: bob.clone(),
                track_id: "TR_VID_1".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackUnpublished {
                participant_id: bob.clone(),
                track_id: "TR_SAUD".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if let Some(p) = st.participants.get(&bob) {
                        if !p.has_screenshare_video
                            && p.screenshare_video_track_ids.is_empty()
                            && !p.has_screenshare_audio
                            && p.screenshare_audio_track_ids.is_empty()
                        {
                            break;
                        }
                    }
                }
            }
        })
        .await
        .expect("unpublished clears both published states");

        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_VID_2".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_SAUD_2".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();
        let (_vtx2, vrx2) = frame_channel::<RawVideoFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_VID_2".to_owned(),
                frames: vrx2,
            })
            .await
            .unwrap();
        let (_atx2, arx2) = frame_channel::<RawAudioFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_SAUD_2".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
                frames: arx2,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if let Some(p) = st.participants.get(&bob) {
                        if p.has_screenshare_video
                            && p.screenshare_video_subscribed
                            && p.screenshare_video_track_ids == vec!["TR_VID_2".to_owned()]
                            && p.has_screenshare_audio
                            && p.screenshare_audio_subscribed
                            && p.screenshare_audio_track_ids == vec!["TR_SAUD_2".to_owned()]
                        {
                            break;
                        }
                    }
                }
            }
        })
        .await
        .expect("new track SIDs TR_VID_2 and TR_SAUD_2 auto-subscribe cleanly");

        // 4. Verify session calls never touched TR_MIC and recorded video+audio in exact order.
        let recorded = calls.lock().unwrap().clone();
        assert!(
            recorded.iter().all(|(_, tid, _)| tid != "TR_MIC"),
            "Stop Watching must never touch Microphone track: {recorded:?}"
        );
        assert_eq!(
            recorded,
            vec![
                (bob.clone(), "TR_VID_1".to_owned(), false),
                (bob.clone(), "TR_SAUD".to_owned(), false),
                (bob.clone(), "TR_SAUD".to_owned(), false),
                (bob.clone(), "TR_VID_1".to_owned(), true),
                (bob.clone(), "TR_SAUD".to_owned(), true),
                (bob.clone(), "TR_VID_1".to_owned(), false),
                (bob.clone(), "TR_SAUD".to_owned(), false),
                (bob.clone(), "TR_VID_2".to_owned(), true),
                (bob.clone(), "TR_SAUD_2".to_owned(), true),
            ]
        );

        tr_tx
            .send_async(TransportEvent::ParticipantDisconnected {
                participant_id: bob.clone(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if !st.participants.contains_key(&bob) {
                        break;
                    }
                }
            }
        })
        .await
        .expect("participant disconnect clears published/unsubscribed state");

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_auto_watch_false_skips_screenshare_allows_manual_watch_and_live_toggle() {
        type SubCalls = Arc<StdMutex<Vec<(String, String, bool)>>>;
        struct SubSession {
            local_id: String,
            calls: SubCalls,
            evt_tx: flume::Sender<TransportEvent>,
        }
        impl RtcTransportSession for SubSession {
            fn local_identity(&self) -> &str {
                &self.local_id
            }
            fn is_e2ee_enabled(&self) -> bool {
                false
            }
            fn is_data_encryption_enabled(&self) -> bool {
                false
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                let (tx, _rx) = frame_channel::<RawAudioFrame>(4);
                Box::pin(async move { Ok(tx) })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn set_remote_track_subscribed<'a>(
                &'a self,
                participant_id: &'a str,
                track_id: &'a str,
                subscribed: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                self.calls.lock().unwrap().push((
                    participant_id.to_owned(),
                    track_id.to_owned(),
                    subscribed,
                ));
                let tx = self.evt_tx.clone();
                let pid = participant_id.to_owned();
                let tid = track_id.to_owned();
                Box::pin(async move {
                    if subscribed {
                        if tid.contains("SAUD") {
                            let (_ftx, frx) = frame_channel::<RawAudioFrame>(2);
                            let _ = tx
                                .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                                    participant_id: pid,
                                    track_id: tid,
                                    role: AudioTrackRole::ScreenShareAudio,
                                    frames: frx,
                                })
                                .await;
                        } else {
                            let (_ftx, frx) = frame_channel::<RawVideoFrame>(2);
                            let _ = tx
                                .send_async(TransportEvent::RemoteVideoTrackSubscribed {
                                    participant_id: pid,
                                    track_id: tid,
                                    frames: frx,
                                })
                                .await;
                        }
                    }
                    Ok(())
                })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct SubTransport {
            calls: SubCalls,
            evt_tx: StdMutex<Option<flume::Sender<TransportEvent>>>,
        }
        impl RtcTransport for SubTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (tx, rx) = flume::bounded(32);
                *self.evt_tx.lock().unwrap() = Some(tx.clone());
                Ok((
                    Box::new(SubSession {
                        local_id: req.local_sfu_identity.clone(),
                        calls: Arc::clone(&self.calls),
                        evt_tx: tx,
                    }),
                    rx,
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let calls: SubCalls = Arc::new(StdMutex::new(Vec::new()));
        let tr = Arc::new(SubTransport {
            calls: Arc::clone(&calls),
            evt_tx: StdMutex::new(None),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };
        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        // Turn auto-watch OFF before joining the call.
        bridge.send(RtcCommand::SetAutoWatchScreenshares(false));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if !st.auto_watch_screenshares {
                        break;
                    }
                }
            }
        })
        .await
        .expect("auto_watch_screenshares set to false");

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(
                bridge.evt_rx.recv_async().await,
                Ok(RtcEvent::StateChanged(st)) if st.connection == CallConnectionState::Connected
            ) {}
        })
        .await
        .expect("connected");

        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        let bob = "@bob:localhost:8008:BDEV".to_owned();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: bob.clone(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();
        // Voice mic track must still be accepted normally even when auto_watch=false.
        let (_mtx, mrx) = frame_channel::<RawAudioFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_MIC".to_owned(),
                role: AudioTrackRole::Voice,
                frames: mrx,
            })
            .await
            .unwrap();
        // Publish screenshare video + audio while auto_watch_screenshares == false.
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_VID_1".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_SAUD_1".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if let Some(p) = st.participants.get(&bob) {
                        if p.has_screenshare_video
                            && !p.screenshare_video_subscribed
                            && p.has_screenshare_audio
                            && !p.screenshare_audio_subscribed
                        {
                            break;
                        }
                    }
                }
            }
        })
        .await
        .expect("published tracks remain unsubscribed when auto_watch=false");
        assert!(
            calls.lock().unwrap().is_empty(),
            "must not call set_remote_track_subscribed when auto_watch=false"
        );

        // Race guard: unexpected TrackSubscribed while unsubscribed drops frames and calls set_subscribed(false).
        let (_vtx_r, vrx_r) = frame_channel::<RawVideoFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_VID_1".to_owned(),
                frames: vrx_r,
            })
            .await
            .unwrap();
        let (_atx_r, arx_r) = frame_channel::<RawAudioFrame>(2);
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id: bob.clone(),
                track_id: "TR_SAUD_1".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
                frames: arx_r,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while calls.lock().unwrap().len() < 2 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("race guard unsubscribes unexpected TrackSubscribed");
        assert_eq!(
            *calls.lock().unwrap(),
            vec![
                (bob.clone(), "TR_VID_1".to_owned(), false),
                (bob.clone(), "TR_SAUD_1".to_owned(), false),
            ]
        );
        while let Ok(ev) = bridge.evt_rx.try_recv() {
            assert!(
                !matches!(ev, RtcEvent::RemoteVideoTrackAttached { .. }),
                "race guard must never attach suppressed remote video"
            );
        }

        // Clicking Watch Stream subscribes BOTH video and ScreenShareAudio.
        bridge.send(RtcCommand::SetRemoteScreenshareWatching {
            participant_id: bob.clone(),
            video_track_id: "TR_VID_1".to_owned(),
            subscribed: true,
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if let Some(p) = st.participants.get(&bob) {
                        if p.screenshare_video_subscribed && p.screenshare_audio_subscribed {
                            break;
                        }
                    }
                }
            }
        })
        .await
        .expect("manual Watch Stream subscribes both video and audio");

        // Toggling auto_watch ON then publishing TR_VID_2 auto-subscribes TR_VID_2.
        bridge.send(RtcCommand::SetAutoWatchScreenshares(true));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.auto_watch_screenshares {
                        break;
                    }
                }
            }
        })
        .await
        .expect("auto_watch toggled back ON");
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_VID_2".to_owned(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.participants.get(&bob).is_some_and(|p| {
                        p.screenshare_video_track_ids
                            .contains(&"TR_VID_2".to_owned())
                            && p.screenshare_video_subscribed
                    }) {
                        break;
                    }
                }
            }
        })
        .await
        .expect("TR_VID_2 auto-subscribes after toggling auto_watch ON");

        // Toggling auto_watch OFF leaves active share intact while newly published TR_VID_3 stays unsubscribed.
        bridge.send(RtcCommand::SetAutoWatchScreenshares(false));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if !st.auto_watch_screenshares {
                        break;
                    }
                }
            }
        })
        .await
        .expect("auto_watch toggled OFF live");
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_VID_3".to_owned(),
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.participants.get(&bob).is_some_and(|p| {
                        p.screenshare_video_track_ids
                            .contains(&"TR_VID_3".to_owned())
                            && p.screenshare_video_subscribed
                    }) {
                        break;
                    }
                }
            }
        })
        .await
        .expect("active share stays subscribed while TR_VID_3 is recorded as published");
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|(_, tid, sub)| !(tid == "TR_VID_3" && *sub)),
            "TR_VID_3 must not be auto-subscribed when auto_watch=false"
        );
        assert!(
            calls
                .lock()
                .unwrap()
                .iter()
                .all(|(_, tid, _)| tid != "TR_MIC"),
            "Voice mic track must never be suppressed or unsubscribed"
        );

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_rejoin_unsubscribed_share_unpublish_then_auto_watch_attaches_new_share() {
        type SubCalls = Arc<StdMutex<Vec<(String, String, bool)>>>;
        struct RejoinSession {
            local_id: String,
            calls: SubCalls,
            evt_tx: flume::Sender<TransportEvent>,
        }
        impl RtcTransportSession for RejoinSession {
            fn local_identity(&self) -> &str {
                &self.local_id
            }
            fn is_e2ee_enabled(&self) -> bool {
                false
            }
            fn is_data_encryption_enabled(&self) -> bool {
                false
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                let (tx, _rx) = frame_channel::<RawAudioFrame>(4);
                Box::pin(async move { Ok(tx) })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn set_remote_track_subscribed<'a>(
                &'a self,
                participant_id: &'a str,
                track_id: &'a str,
                subscribed: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                self.calls.lock().unwrap().push((
                    participant_id.to_owned(),
                    track_id.to_owned(),
                    subscribed,
                ));
                let tx = self.evt_tx.clone();
                let pid = participant_id.to_owned();
                let tid = track_id.to_owned();
                Box::pin(async move {
                    if subscribed {
                        if tid.contains("SAUD") {
                            let (_ftx, frx) = frame_channel::<RawAudioFrame>(2);
                            let _ = tx
                                .send_async(TransportEvent::RemoteAudioTrackSubscribed {
                                    participant_id: pid,
                                    track_id: tid,
                                    role: AudioTrackRole::ScreenShareAudio,
                                    frames: frx,
                                })
                                .await;
                        } else {
                            let (_ftx, frx) = frame_channel::<RawVideoFrame>(2);
                            let _ = tx
                                .send_async(TransportEvent::RemoteVideoTrackSubscribed {
                                    participant_id: pid,
                                    track_id: tid,
                                    frames: frx,
                                })
                                .await;
                        }
                    }
                    Ok(())
                })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }
        struct RejoinTransport {
            calls: SubCalls,
            evt_tx: StdMutex<Option<flume::Sender<TransportEvent>>>,
        }
        impl RtcTransport for RejoinTransport {
            async fn connect(
                &self,
                req: ConnectRequest,
            ) -> Result<
                (
                    Box<dyn RtcTransportSession>,
                    flume::Receiver<TransportEvent>,
                ),
                RtcError,
            > {
                let (tx, rx) = flume::bounded(32);
                *self.evt_tx.lock().unwrap() = Some(tx.clone());
                Ok((
                    Box::new(RejoinSession {
                        local_id: req.local_sfu_identity.clone(),
                        calls: Arc::clone(&self.calls),
                        evt_tx: tx,
                    }),
                    rx,
                ))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@bob:localhost:8008".to_owned(),
            device_id: "BDEV".to_owned(),
            ..Default::default()
        });
        let calls: SubCalls = Arc::new(StdMutex::new(Vec::new()));
        let tr = Arc::new(RejoinTransport {
            calls: Arc::clone(&calls),
            evt_tx: StdMutex::new(None),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };
        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        // 1. Set auto_watch=false, join call #1, leave call #1.
        bridge.send(RtcCommand::SetAutoWatchScreenshares(false));
        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(
                bridge.evt_rx.recv_async().await,
                Ok(RtcEvent::StateChanged(st)) if st.connection == CallConnectionState::Connected && !st.auto_watch_screenshares
            ) {}
        })
        .await
        .expect("call #1 connected");
        bridge.send(RtcCommand::LeaveCall);
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(
                bridge.evt_rx.recv_async().await,
                Ok(RtcEvent::StateChanged(st)) if st.connection == CallConnectionState::Idle
            ) {}
        })
        .await
        .expect("call #1 left cleanly");

        // 2. Rejoin call #2 with auto_watch=false.
        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !matches!(
                bridge.evt_rx.recv_async().await,
                Ok(RtcEvent::StateChanged(st)) if st.connection == CallConnectionState::Connected && !st.auto_watch_screenshares
            ) {}
        })
        .await
        .expect("call #2 connected");

        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        let alice = "@alice:localhost:8008:ADEV".to_owned();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: alice.clone(),
                display_name: Some("Alice".to_owned()),
            })
            .await
            .unwrap();

        // 3. Unsubscribed share #2 published and unpublished without ever subscribing.
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: alice.clone(),
                track_id: "TR_VID_2".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackPublished {
                participant_id: alice.clone(),
                track_id: "TR_SAUD_2".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.participants.get(&alice).is_some_and(|p| {
                        p.has_screenshare_video
                            && !p.screenshare_video_subscribed
                            && p.has_screenshare_audio
                            && !p.screenshare_audio_subscribed
                    }) {
                        break;
                    }
                }
            }
        })
        .await
        .expect("share #2 stays unsubscribed");
        assert!(calls.lock().unwrap().is_empty());

        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackUnpublished {
                participant_id: alice.clone(),
                track_id: "TR_VID_2".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackUnpublished {
                participant_id: alice.clone(),
                track_id: "TR_SAUD_2".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st
                        .participants
                        .get(&alice)
                        .is_some_and(|p| !p.has_screenshare_video && !p.has_screenshare_audio)
                    {
                        break;
                    }
                }
            }
        })
        .await
        .expect("share #2 unpublished cleanly");

        // 4. Toggle auto_watch=true and publish brand-new share #3.
        bridge.send(RtcCommand::SetAutoWatchScreenshares(true));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.auto_watch_screenshares {
                        break;
                    }
                }
            }
        })
        .await
        .expect("auto_watch toggled ON");

        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: alice.clone(),
                track_id: "TR_VID_3".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackPublished {
                participant_id: alice.clone(),
                track_id: "TR_SAUD_3".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();

        let mut saw_attached_vid_3 = false;
        let mut saw_subscribed_state_3 = false;
        tokio::time::timeout(Duration::from_secs(2), async {
            while !(saw_attached_vid_3 && saw_subscribed_state_3) {
                match bridge.evt_rx.recv_async().await {
                    Ok(RtcEvent::RemoteVideoTrackAttached {
                        participant_id,
                        track_id,
                        ..
                    }) if participant_id == alice && track_id == "TR_VID_3" => {
                        saw_attached_vid_3 = true;
                    }
                    Ok(RtcEvent::StateChanged(st))
                        if st.participants.get(&alice).is_some_and(|p| {
                            p.screenshare_video_track_ids == vec!["TR_VID_3".to_owned()]
                                && p.screenshare_video_subscribed
                                && p.screenshare_audio_track_ids == vec!["TR_SAUD_3".to_owned()]
                                && p.screenshare_audio_subscribed
                        }) =>
                    {
                        saw_subscribed_state_3 = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("share #3 auto-subscribes and emits RemoteVideoTrackAttached");

        let recorded = calls.lock().unwrap().clone();
        assert!(recorded.contains(&(alice.clone(), "TR_VID_3".to_owned(), true)));
        assert!(recorded.contains(&(alice, "TR_SAUD_3".to_owned(), true)));

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    fn test_mock_session() -> MockSession {
        MockSession {
            local_id: "@alice:localhost:8008:ADEV".to_owned(),
            installed_keys: Arc::new(StdMutex::new(Vec::new())),
            screenshare_published: Arc::new(AtomicBool::new(false)),
            disconnected: Arc::new(AtomicBool::new(false)),
        }
    }

    fn test_active_call_runtime() -> ActiveCallRuntime {
        let (mixer_cmd_tx, _mixer_cmd_rx) = flume::bounded(4);
        ActiveCallRuntime {
            room_id: "!r:localhost:8008".to_owned(),
            room_encrypted: true,
            local_user_id: "@alice:localhost:8008".to_owned(),
            local_device_id: "ADEV".to_owned(),
            local_sfu_identity: "@alice:localhost:8008:ADEV".to_owned(),
            focus: LivekitFocusSpec {
                alias: "!r:localhost:8008".to_owned(),
                service_url: "http://localhost:8080".to_owned(),
            },
            created_ts_ms: 1,
            membership_ttl_ms: FALLBACK_MEMBERSHIP_EXPIRES_MS,
            local_joined_ts_ms: 1,
            own_server_ts_anchored: true,
            initial_own_ts_ms: None,
            min_takeover_baseline_ts_ms: 0,
            delayed_leave_id: None,
            heartbeat_task: None,
            mic_pump_task: None,
            mic_sfu_tx_slot: Arc::new(StdMutex::new(None)),
            pending_mic_profile_republish: None,
            mixer_task: None,
            mixer_cmd_tx,
            mic_session: None,
            mic_loopback_session: None,
            mic_loopback_tx_slot: Arc::new(StdMutex::new(None)),
            last_published_testing_mic: false,
            playback_session: None,
            playback_tx_slot: Arc::new(StdMutex::new(None)),
            screenshare_stopper: None,
            screenshare_audio_stopper: None,
            screenshare_audio_watch_task: None,
            dual_slot_status_rx: None,
            local_screenshare_audio_published: false,
            screenshare_generation: 0,
            screenshare_tee_task: None,
            local_preview_attached: false,
            published_remote_video_tracks: HashMap::new(),
            remote_video_tracks: HashMap::new(),
            unsubscribed_remote_video_tracks: BTreeSet::new(),
            published_remote_screenshare_audio_tracks: HashMap::new(),
            remote_screenshare_audio_tracks: HashMap::new(),
            unsubscribed_remote_screenshare_audio_tracks: BTreeSet::new(),
            requested_watch_video_tracks: BTreeSet::new(),
            requested_watch_audio_tracks: BTreeSet::new(),
            tray_paused_video_tracks: BTreeSet::new(),
            signalling_sub: None,
            transport_rx: None,
            session: None,
            key_ring: ParticipantKeyRing::with_seed(
                "@alice:localhost:8008".to_owned(),
                "ADEV".to_owned(),
                [0x11; 32],
            ),
            members: Vec::new(),
            pending_unconfirmed_keys: HashMap::new(),
            e2ee_track_errors: HashMap::new(),
            e2ee_error_since: HashMap::new(),
            e2ee_recovery_state: None,
            e2ee_verified_tracks: 0,
            #[cfg(feature = "audio-io")]
            aec_cleanup: None,
        }
    }

    fn test_call_member(user_id: &str, device_id: &str) -> CallMemberRecord {
        CallMemberRecord {
            user_id: user_id.to_owned(),
            device_id: device_id.to_owned(),
            state_key: format!("_{user_id}_{device_id}_m.call"),
            created_ts_ms: now_ms(),
            expires_ms: 60_000,
            foci_preferred: vec![],
        }
    }

    #[tokio::test]
    async fn crash_rejoin_fresh_key_at_index_zero_invalidates_delivery_and_resends_local_key() {
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let mut state = RtcState::new(HardwareCapabilities::default());
        let mut rt = test_active_call_runtime();
        rt.members
            .push(test_call_member("@bob:localhost:8008", "BDEV"));
        let bob_peer = ("@bob:localhost:8008".to_owned(), "BDEV".to_owned());
        rt.key_ring
            .reconcile_peers(std::slice::from_ref(&bob_peer))
            .unwrap();
        rt.key_ring
            .mark_delivered(std::slice::from_ref(&bob_peer), 0);
        assert!(rt.key_ring.peers_needing_local_key().is_empty());
        let mut active = Some(rt);
        let (evt_tx, _evt_rx) = flume::bounded(16);

        let make_payload = |key_byte: u8, sent_ts: u64| crate::signalling::EncryptionKeysPayload {
            room_id: Some("!r:localhost:8008".to_owned()),
            call_id: String::new(),
            device_id: "BDEV".to_owned(),
            sent_ts: Some(sent_ts),
            keys: vec![crate::signalling::EncodedMediaKey {
                index: 0,
                key: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    [key_byte; 32],
                ),
            }],
        };

        // Initial key announcement; local key is delivered and tracked.
        handle_signalling_event(
            SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@bob:localhost:8008".to_owned(),
                payload: make_payload(0x22, 100),
            },
            &mut state,
            &mut active,
            &sig,
            &evt_tx,
        )
        .await;
        {
            let rt = active.as_mut().unwrap();
            rt.key_ring
                .mark_delivered(std::slice::from_ref(&bob_peer), 0);
            assert!(rt.key_ring.peers_needing_local_key().is_empty());
        }
        sig.sent_keys.lock().unwrap().clear();

        // Same-device crash-rejoin: fresh key at index 0 with newer sent_ts, no leave event.
        handle_signalling_event(
            SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: "@bob:localhost:8008".to_owned(),
                payload: make_payload(0x33, 200),
            },
            &mut state,
            &mut active,
            &sig,
            &evt_tx,
        )
        .await;

        let rt = active.as_ref().unwrap();
        assert_eq!(
            rt.key_ring.keys_for_peer("@bob:localhost:8008", "BDEV"),
            vec![(0, vec![0x33; 32])]
        );
        let sent = sig.sent_keys.lock().unwrap();
        assert_eq!(sent.len(), 1, "local key must be re-sent to rejoined peer");
        assert_eq!(sent[0].1, vec![bob_peer]);
    }

    #[tokio::test]
    async fn periodic_local_key_retry_dispatches_when_peers_pending() {
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let mut ring = ParticipantKeyRing::with_seed(
            "@alice:localhost:8008".to_owned(),
            "ADEV".to_owned(),
            [0x11; 32],
        );
        let bob = ("@bob:localhost:8008".to_owned(), "BDEV".to_owned());
        ring.reconcile_peers(std::slice::from_ref(&bob)).unwrap();
        assert_eq!(ring.peers_needing_local_key(), vec![bob.clone()]);

        let mut retry_ticks = 0u64;
        let mut sent = false;
        for _ in 0..LOCAL_KEY_RETRY_INTERVAL_SECS {
            let has_pending = !ring.peers_needing_local_key().is_empty();
            if tick_local_key_retry(&mut retry_ticks, has_pending) {
                send_pending_local_keys("!r:localhost:8008", &mut ring, &sig).await;
                sent = true;
            }
        }
        assert!(sent, "periodic retry must dispatch pending local keys");
        assert_eq!(sig.sent_keys.lock().unwrap().len(), 1);
        assert_eq!(sig.sent_keys.lock().unwrap()[0].1, vec![bob]);
        assert!(ring.peers_needing_local_key().is_empty());

        assert!(!tick_local_key_retry(&mut retry_ticks, false));
        assert_eq!(retry_ticks, 0);
    }

    #[tokio::test]
    async fn participant_disconnected_refreshes_e2ee_status_cleanly() {
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let mut state = RtcState::new(HardwareCapabilities::default());
        let mut rt = test_active_call_runtime();
        rt.session = Some(Box::new(test_mock_session()));
        let bob = ("@bob:localhost:8008".to_owned(), "BDEV".to_owned());
        let carol = ("@carol:localhost:8008".to_owned(), "CDEV".to_owned());
        rt.key_ring
            .reconcile_peers(&[bob.clone(), carol.clone()])
            .unwrap();
        rt.key_ring.ingest_remote_keys(
            &bob.0,
            &bob.1,
            vec![(0, zeroize::Zeroizing::new(vec![0x44; 32]))],
        );
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            user_id: bob.0.clone(),
            device_id: bob.1.clone(),
            display_name: Some("Bob".to_owned()),
        });
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@carol:localhost:8008:CDEV".to_owned(),
            user_id: carol.0.clone(),
            device_id: carol.1.clone(),
            display_name: Some("Carol".to_owned()),
        });
        rt.e2ee_track_errors.insert(
            "@carol:localhost:8008:CDEV".to_owned(),
            "MissingKey".to_owned(),
        );
        let mut active = Some(rt);
        let (evt_tx, _evt_rx) = flume::bounded(16);
        let shared_mixer = Arc::new(SharedMixerGains::default());
        let mut limiter = SoundboardRateLimiter::default();

        refresh_e2ee_status(&mut state, active.as_ref().unwrap(), &evt_tx).await;
        assert!(matches!(
            state.telemetry.e2ee_status,
            CallE2eeStatus::NegotiatingKeys {
                keys_installed: 1,
                expected_peers: 2
            }
        ));

        let disconnected = handle_transport_event(
            TransportEvent::ParticipantDisconnected {
                participant_id: "@carol:localhost:8008:CDEV".to_owned(),
            },
            &mut state,
            &mut active,
            &sig,
            &shared_mixer,
            &mut limiter,
            &evt_tx,
            false,
        )
        .await;
        assert!(!disconnected);
        let rt = active.as_ref().unwrap();
        assert!(rt.e2ee_track_errors.is_empty());
        assert!(!state
            .participants
            .contains_key("@carol:localhost:8008:CDEV"));
        assert_eq!(
            state.telemetry.e2ee_status,
            CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 1,
            }
        );
    }

    #[test]
    fn ghost_non_sfu_member_does_not_trap_e2ee_status_but_live_unkeyed_peer_keeps_syncing() {
        let mut rt = test_active_call_runtime();
        let ghost_bob = ("@bob:localhost:8008".to_owned(), "BDEV".to_owned());
        let carol = ("@carol:localhost:8008".to_owned(), "CDEV".to_owned());
        rt.members
            .push(test_call_member("@bob:localhost:8008", "BDEV"));
        rt.key_ring
            .reconcile_peers(&[ghost_bob.clone(), carol.clone()])
            .unwrap();
        rt.key_ring.ingest_remote_keys(
            &carol.0,
            &carol.1,
            vec![(0, zeroize::Zeroizing::new(vec![0x55; 32]))],
        );
        let mut state = RtcState::new(HardwareCapabilities::default());
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@carol:localhost:8008:CDEV".to_owned(),
            user_id: carol.0.clone(),
            device_id: carol.1.clone(),
            display_name: None,
        });
        let session = test_mock_session();
        assert_eq!(
            compute_e2ee_status(&rt, &session, &state),
            CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 1,
            }
        );

        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@dave:localhost:8008:DDEV".to_owned(),
            user_id: "@dave:localhost:8008".to_owned(),
            device_id: "DDEV".to_owned(),
            display_name: None,
        });
        rt.key_ring
            .reconcile_peers(&[
                ghost_bob,
                carol,
                ("@dave:localhost:8008".to_owned(), "DDEV".to_owned()),
            ])
            .unwrap();
        assert_eq!(
            compute_e2ee_status(&rt, &session, &state),
            CallE2eeStatus::NegotiatingKeys {
                keys_installed: 1,
                expected_peers: 2,
            }
        );
    }

    #[tokio::test]
    async fn deafen_silences_voice_but_preserves_screenshare_audio_in_playback_mixer() {
        use crate::mixer::{ParticipantGainSlots, ParticipantVolumeOverride};
        use ratrix_media::frame_channel;
        use std::time::Instant;

        let shared_mixer = Arc::new(SharedMixerGains::default());
        shared_mixer.set_deafened(true);
        let (cmd_tx, cmd_rx) = flume::bounded(8);
        let (pb_tx, pb_rx) = frame_channel(8);
        let playback_tx_slot = Arc::new(StdMutex::new(Some(pb_tx)));
        let (evt_tx, _evt_rx) = flume::bounded(8);
        let handle = spawn_playback_mixer_task(
            Arc::clone(&shared_mixer),
            cmd_rx,
            playback_tx_slot,
            evt_tx,
            false,
        );

        let (voice_tx, voice_rx) = frame_channel(8);
        let (ss_tx, ss_rx) = frame_channel(8);
        let peer_id = "@bob:localhost:8008:BDEV".to_owned();
        let gain_slots = Arc::new(ParticipantGainSlots::new(
            ParticipantVolumeOverride::default(),
            true,
        ));
        cmd_tx
            .send(MixerTrackCmd::Add {
                participant_id: peer_id.clone(),
                track_id: "voice-1".to_owned(),
                role: AudioTrackRole::Voice,
                frames: voice_rx,
                gain_slots: Arc::clone(&gain_slots),
            })
            .unwrap();
        cmd_tx
            .send(MixerTrackCmd::Add {
                participant_id: peer_id,
                track_id: "ss-audio-1".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
                frames: ss_rx,
                gain_slots,
            })
            .unwrap();

        let voice_frame = RawAudioFrame::new(
            CANONICAL_AUDIO_SAMPLE_RATE_HZ,
            AudioChannels::Stereo,
            vec![0.5f32; 960 * 2],
            1,
        )
        .unwrap();
        let ss_frame = RawAudioFrame::new(
            CANONICAL_AUDIO_SAMPLE_RATE_HZ,
            AudioChannels::Stereo,
            vec![0.25f32; 960 * 2],
            1,
        )
        .unwrap();
        let _ = voice_tx.send_drop_oldest(voice_frame);
        let _ = ss_tx.send_drop_oldest(ss_frame);

        let mut saw_screenshare_only = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if let Ok(Some(mixed)) =
                tokio::time::timeout(Duration::from_millis(200), pb_rx.recv()).await
            {
                let peak = mixed
                    .samples()
                    .iter()
                    .fold(0.0f32, |acc, s| acc.max(s.abs()));
                if peak > 0.05 {
                    assert!(
                        peak < 0.4,
                        "expected deafen to silence 0.5 Voice while keeping 0.25 ScreenShareAudio, got peak={peak}"
                    );
                    saw_screenshare_only = true;
                    break;
                }
            }
        }
        assert!(
            saw_screenshare_only,
            "expected ScreenShareAudio frame while deafened"
        );

        drop(cmd_tx);
        handle.abort();
        let _ = handle.await;
    }

    #[tokio::test]
    async fn receiver_voice_ear_protection_clamps_200pct_pop_while_screenshare_stays_full_range() {
        use crate::mixer::{ParticipantGainSlots, ParticipantVolumeOverride};
        use ratrix_media::{
            compute_audio_level, frame_channel, EAR_PROTECTION_PEAK_CEILING,
            EAR_PROTECTION_RMS_CEILING,
        };
        use std::time::Instant;

        let sr = CANONICAL_AUDIO_SAMPLE_RATE_HZ as f32;

        // 1. Remote Voice stream at 2.0x user volume boost with a sustained 0 dBFS 1 kHz burst + pop.
        let shared_mixer = Arc::new(SharedMixerGains::default());
        let (cmd_tx, cmd_rx) = flume::bounded(8);
        let (pb_tx, pb_rx) = frame_channel(32);
        let playback_tx_slot = Arc::new(StdMutex::new(Some(pb_tx)));
        let (evt_tx, _evt_rx) = flume::bounded(8);
        let handle = spawn_playback_mixer_task(
            Arc::clone(&shared_mixer),
            cmd_rx,
            playback_tx_slot,
            evt_tx,
            false,
        );

        let (voice_tx, voice_rx) = frame_channel(32);
        let mut ov = ParticipantVolumeOverride::default();
        ov.set_gain(AudioTrackRole::Voice, 2.0);
        let gain_slots = Arc::new(ParticipantGainSlots::new(ov, false));
        cmd_tx
            .send(MixerTrackCmd::Add {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                track_id: "voice-hot".to_owned(),
                role: AudioTrackRole::Voice,
                frames: voice_rx,
                gain_slots,
            })
            .unwrap();

        // Feed 150 ms (15 x 10 ms) of 0 dBFS 1 kHz sine (boosted to 2.0x = +6 dBFS pre-safety).
        let mut total_samples = 0usize;
        for f in 0..15 {
            let mut stereo = Vec::with_capacity(STEREO_10MS_SAMPLES);
            for i in 0..480 {
                let s =
                    (2.0 * std::f32::consts::PI * 1_000.0 * (total_samples + i) as f32 / sr).sin();
                stereo.push(s);
                stereo.push(s);
            }
            if f == 0 {
                // Inject a rail-to-rail pop at sample 0.
                stereo[0] = 1.0;
                stereo[1] = -1.0;
            }
            total_samples += 480;
            let frame =
                RawAudioFrame::new_48khz(AudioChannels::Stereo, stereo, (f as u64) * 10_000)
                    .unwrap();
            let _ = voice_tx.send_drop_oldest(frame);
        }

        let mut voice_frames_seen = 0usize;
        let mut voice_peak_max = 0.0_f32;
        let mut voice_tail_rms = 0.0_f32;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && voice_frames_seen < 12 {
            if let Ok(Some(mixed)) =
                tokio::time::timeout(Duration::from_millis(200), pb_rx.recv()).await
            {
                let lvl = compute_audio_level(mixed.samples());
                if lvl.peak > 0.01 {
                    voice_frames_seen += 1;
                    voice_peak_max = voice_peak_max.max(lvl.peak);
                    voice_tail_rms = lvl.rms;
                }
            }
        }
        assert!(voice_frames_seen >= 10, "expected >= 10 mixed voice frames");
        assert!(
            voice_peak_max <= EAR_PROTECTION_PEAK_CEILING + 1e-4,
            "2.0x boosted remote Voice peak {voice_peak_max} exceeded -3.0 dBFS ceiling"
        );
        assert!(
            voice_tail_rms <= EAR_PROTECTION_RMS_CEILING + 0.015,
            "2.0x boosted remote Voice RMS {voice_tail_rms} exceeded -10.0 dBFS ceiling"
        );

        drop(cmd_tx);
        handle.abort();
        let _ = handle.await;

        // 2. Remote ScreenShareAudio stream is NOT clamped by the voice ear-protection limiter:
        //    a -2.5 dBFS peak (~0.75 peak, ~0.53 RMS = -5.5 dBFS RMS) music sine passes full-range.
        let shared_mixer2 = Arc::new(SharedMixerGains::default());
        let (cmd_tx2, cmd_rx2) = flume::bounded(8);
        let (pb_tx2, pb_rx2) = frame_channel(32);
        let playback_tx_slot2 = Arc::new(StdMutex::new(Some(pb_tx2)));
        let (evt_tx2, _evt_rx2) = flume::bounded(8);
        let handle2 = spawn_playback_mixer_task(
            Arc::clone(&shared_mixer2),
            cmd_rx2,
            playback_tx_slot2,
            evt_tx2,
            false,
        );

        let (ss_tx, ss_rx) = frame_channel(32);
        let ss_slots = Arc::new(ParticipantGainSlots::new(
            ParticipantVolumeOverride::default(),
            false,
        ));
        cmd_tx2
            .send(MixerTrackCmd::Add {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
                track_id: "ss-music".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
                frames: ss_rx,
                gain_slots: ss_slots,
            })
            .unwrap();

        let mut ss_samples = 0usize;
        for f in 0..10 {
            let mut stereo = Vec::with_capacity(STEREO_10MS_SAMPLES);
            for i in 0..480 {
                // 0.75 amplitude 1 kHz sine: peak 0.75 (> 0.7079 voice peak ceiling), RMS 0.53 (> 0.3162 voice RMS ceiling),
                // below master bus knee (0.794).
                let s = 0.75
                    * (2.0 * std::f32::consts::PI * 1_000.0 * (ss_samples + i) as f32 / sr).sin();
                stereo.push(s);
                stereo.push(s);
            }
            ss_samples += 480;
            let frame =
                RawAudioFrame::new_48khz(AudioChannels::Stereo, stereo, (f as u64) * 10_000)
                    .unwrap();
            let _ = ss_tx.send_drop_oldest(frame);
        }

        let mut ss_peak_max = 0.0_f32;
        let mut ss_rms_max = 0.0_f32;
        let mut ss_seen = 0usize;
        let deadline2 = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline2 && ss_seen < 6 {
            if let Ok(Some(mixed)) =
                tokio::time::timeout(Duration::from_millis(200), pb_rx2.recv()).await
            {
                let lvl = compute_audio_level(mixed.samples());
                if lvl.peak > 0.1 {
                    ss_seen += 1;
                    ss_peak_max = ss_peak_max.max(lvl.peak);
                    ss_rms_max = ss_rms_max.max(lvl.rms);
                }
            }
        }
        assert!(ss_seen >= 4, "expected >= 4 ScreenShareAudio frames");
        assert!(
            ss_peak_max > 0.74,
            "ScreenShareAudio must bypass voice peak limiter: expected > 0.74, got {ss_peak_max}"
        );
        assert!(
            ss_rms_max > 0.50,
            "ScreenShareAudio must bypass voice RMS limiter: expected > 0.50, got {ss_rms_max}"
        );

        drop(cmd_tx2);
        handle2.abort();
        let _ = handle2.await;
    }

    #[tokio::test]
    async fn screenshare_audio_ended_watcher_forwards_late_error_with_generation() {
        let (ended_tx, ended_rx) = flume::bounded(1);
        let (notify_tx, notify_rx) = flume::bounded(1);
        let watcher = spawn_screenshare_audio_ended_watcher(ended_rx, notify_tx, 7);

        ended_tx
            .send(Some("PipeWire node disconnected".to_owned()))
            .unwrap();
        let msg = tokio::time::timeout(Duration::from_secs(1), notify_rx.recv_async())
            .await
            .expect("watcher should forward ended signal promptly")
            .expect("notify channel open");
        assert_eq!(msg, (7, Some("PipeWire node disconnected".to_owned())));
        let _ = watcher.await;
    }

    #[test]
    fn mic_gate_stage_telemetry_aligns_raw_and_post_gate_when_closed() {
        let mut tel = MicGateStageTelemetry::default();
        let loud = ratrix_media::AudioLevel {
            rms: 0.25,
            peak: 0.5,
            rms_dbfs: -12.0,
            peak_dbfs: -6.0,
        };
        let quiet = ratrix_media::AudioLevel {
            rms: 0.0,
            peak: 0.0,
            rms_dbfs: ratrix_media::SILENCE_DBFS,
            peak_dbfs: -116.0,
        };

        // Speech opens gate first, then quiet frame closes gate.
        tel.record(loud, true);
        assert_eq!(tel.last_post_gate_peak_dbfs, -6.0);
        assert_eq!(tel.window_post_gate_peak_dbfs, -6.0);

        tel.record(quiet, false);
        assert!(!tel.last_gate_open);
        assert_eq!(tel.last_raw_rms_dbfs, ratrix_media::SILENCE_DBFS);
        assert_eq!(tel.last_raw_peak_dbfs, -116.0);
        // Closed gate must report silence for post_gate (never leak prior open -6 dBFS frame).
        assert_eq!(tel.last_post_gate_rms_dbfs, ratrix_media::SILENCE_DBFS);
        assert_eq!(tel.last_post_gate_peak_dbfs, ratrix_media::SILENCE_DBFS);
        // Window peaks stay paired accurately.
        assert_eq!(tel.window_raw_peak_dbfs, -6.0);
        assert_eq!(tel.window_post_gate_peak_dbfs, -6.0);

        tel.reset_window();
        tel.record(quiet, false);
        assert_eq!(tel.window_raw_peak_dbfs, -116.0);
        assert_eq!(tel.window_post_gate_peak_dbfs, ratrix_media::SILENCE_DBFS);
    }

    #[tokio::test]
    async fn stop_screenshare_clears_published_flag_so_leave_call_does_not_double_stop() {
        struct DummyStopper;
        impl ScreenshareCaptureStopper for DummyStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
        }

        let mut rt = test_active_call_runtime();
        rt.screenshare_audio_stopper = Some(Box::new(DummyStopper));
        rt.local_screenshare_audio_published = true;

        stop_screenshare_audio_only(&mut rt, "stop_screenshare").await;
        assert!(rt.screenshare_audio_stopper.is_none());
        assert!(
            !rt.local_screenshare_audio_published,
            "local_screenshare_audio_published must be cleared even when stopper was present"
        );

        let (evt_tx, _evt_rx) = flume::bounded(4);
        let mut agg = TelemetryAggregator::default();
        stop_screenshare_streams(&mut rt, &evt_tx, &mut agg, false, "leave_call").await;
        assert!(!rt.local_screenshare_audio_published);
    }

    #[tokio::test]
    async fn e2ee_identical_key_reannounce_does_not_ping_pong_or_duplicate_install() {
        use base64::Engine as _;
        use std::sync::atomic::AtomicUsize;

        struct CountingKeySession(Arc<AtomicUsize>);
        impl RtcTransportSession for CountingKeySession {
            fn local_identity(&self) -> &str {
                "@alice:localhost:8008:ADEV"
            }
            fn is_e2ee_enabled(&self) -> bool {
                true
            }
            fn is_data_encryption_enabled(&self) -> bool {
                true
            }
            fn set_participant_key<'a>(
                &'a self,
                _: &'a str,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                let c = Arc::clone(&self.0);
                Box::pin(async move {
                    c.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })
            }
            fn ratchet_local_key<'a>(
                &'a self,
                _: u8,
                _: &'a [u8],
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_microphone(
                &mut self,
                _: VoiceProfile,
            ) -> Pin<
                Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>,
            > {
                Box::pin(async { Err(RtcError::Transport("unused".to_owned())) })
            }
            fn set_microphone_muted(
                &mut self,
                _: bool,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_microphone(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_video(
                &mut self,
                _: ScreenshareVideoPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn publish_screenshare_audio(
                &mut self,
                _: ScreenshareAudioPublishSpec,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_audio(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn unpublish_screenshare_video(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn collect_stats(
                &self,
            ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
            {
                Box::pin(async { Ok(RawTransportStats::default()) })
            }
            fn send_encrypted_data(
                &self,
                _: String,
                _: Vec<u8>,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
            fn disconnect(
                &mut self,
            ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
                Box::pin(async { Ok(()) })
            }
        }

        let install_calls = Arc::new(AtomicUsize::new(0));
        let mut rt = test_active_call_runtime();
        let mut state = RtcState::new(HardwareCapabilities::default());
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            user_id: "@bob:localhost:8008".to_owned(),
            device_id: "BDEV".to_owned(),
            display_name: None,
        });
        rt.session = Some(Box::new(CountingKeySession(Arc::clone(&install_calls))));

        let mk_payload = |byte: u8, ts: u64| EncryptionKeysPayload {
            room_id: Some("!r:localhost:8008".to_owned()),
            call_id: "call-1".to_owned(),
            device_id: "BDEV".to_owned(),
            sent_ts: Some(ts),
            keys: vec![crate::signalling::EncodedMediaKey {
                index: 0,
                key: base64::engine::general_purpose::STANDARD.encode([byte; 32]),
            }],
        };

        // 1. Initial key_index=0 announcement is fresh and installs ONCE (deduped canonical == participant_id).
        assert!(
            install_validated_remote_call_keys(
                &mut rt,
                &state,
                "@bob:localhost:8008",
                &mk_payload(0x11, 1000)
            )
            .await
        );
        assert_eq!(install_calls.load(Ordering::SeqCst), 1);

        // 2. Repeated identical bytes with advancing sent_ts MUST NOT be fresh or reinstall.
        assert!(
            !install_validated_remote_call_keys(
                &mut rt,
                &state,
                "@bob:localhost:8008",
                &mk_payload(0x11, 2000)
            )
            .await
        );
        assert_eq!(install_calls.load(Ordering::SeqCst), 1);

        // 3. Crash-rejoin with DIFFERENT bytes at key_index=0 MUST be fresh and reinstall once.
        assert!(
            install_validated_remote_call_keys(
                &mut rt,
                &state,
                "@bob:localhost:8008",
                &mk_payload(0x22, 3000)
            )
            .await
        );
        assert_eq!(install_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn mic_gate_pump_suppresses_outbound_audio_and_feeds_loopback_while_testing_mic() {
        let (mic_tx, mic_rx) = frame_channel::<RawAudioFrame>(4);
        let (sfu_tx, sfu_rx) = frame_channel::<RawAudioFrame>(4);
        let (lb_tx, lb_rx) = frame_channel::<RawAudioFrame>(4);
        let (evt_tx, _evt_rx) = flume::bounded::<RtcEvent>(8);
        let sfu_slot = Arc::new(StdMutex::new(Some(sfu_tx)));
        let lb_slot = Arc::new(StdMutex::new(Some(lb_tx)));
        let voice_gate = Arc::new(StdMutex::new(VoiceGate::new(VoiceInputMode::OpenMic)));
        let mute_deafen = Arc::new(StdMutex::new((false, false, false)));
        let detail = Arc::new(AtomicBool::new(false));
        let testing = Arc::new(AtomicBool::new(true));

        let pump = spawn_mic_gate_pump(
            mic_rx,
            sfu_slot,
            voice_gate,
            mute_deafen,
            evt_tx,
            false,
            detail,
            Arc::clone(&testing),
            Arc::clone(&lb_slot),
        );

        let loud =
            RawAudioFrame::new_48khz(AudioChannels::Mono, vec![0.4_f32; 480], 1_000).unwrap();
        mic_tx.send_drop_oldest(loud.clone()).unwrap();

        let sfu_frame = tokio::time::timeout(Duration::from_secs(1), sfu_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let lb_frame = tokio::time::timeout(Duration::from_secs(1), lb_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            sfu_frame.samples().iter().all(|&s| s == 0.0),
            "outbound call mic audio must be silenced while testing_mic is active"
        );
        assert!(
            lb_frame.samples().iter().all(|&s| (s - 0.4).abs() < 1e-6),
            "local loopback must receive live processed mic audio while testing_mic is active"
        );

        // Turn off testing_mic and clear loopback slot -> outbound voice resumes normally.
        testing.store(false, Ordering::Release);
        *lock_unpoisoned(&lb_slot) = None;
        mic_tx.send_drop_oldest(loud).unwrap();
        let live_sfu = tokio::time::timeout(Duration::from_secs(1), sfu_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(live_sfu.samples().iter().all(|&s| (s - 0.4).abs() < 1e-6));

        drop(mic_tx);
        let _ = tokio::time::timeout(Duration::from_secs(1), pump).await;
    }

    #[tokio::test]
    async fn server_mute_blocks_100_percent_outbound_mic_frames_and_resumes_only_when_locally_unmuted(
    ) {
        let (mic_tx, mic_rx) = frame_channel::<RawAudioFrame>(8);
        let (sfu_tx, sfu_rx) = frame_channel::<RawAudioFrame>(8);
        let (evt_tx, _evt_rx) = flume::bounded::<RtcEvent>(16);
        let sfu_slot = Arc::new(StdMutex::new(Some(sfu_tx)));
        let lb_slot = Arc::new(StdMutex::new(None));
        let voice_gate = Arc::new(StdMutex::new(VoiceGate::new(VoiceInputMode::OpenMic)));
        let mute_deafen = Arc::new(StdMutex::new((false, false, false)));
        let detail = Arc::new(AtomicBool::new(false));
        let testing = Arc::new(AtomicBool::new(false));

        let pump = spawn_mic_gate_pump(
            mic_rx,
            sfu_slot,
            voice_gate,
            Arc::clone(&mute_deafen),
            evt_tx,
            false,
            detail,
            testing,
            lb_slot,
        );

        let loud = |ts: u64| {
            RawAudioFrame::new_48khz(AudioChannels::Mono, vec![0.5_f32; 480], ts).unwrap()
        };

        // 1. Locally unmuted + not server-muted -> audio flows to SFU.
        mic_tx.send_drop_oldest(loud(1_000)).unwrap();
        let f1 = tokio::time::timeout(Duration::from_secs(1), sfu_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(f1.samples().iter().any(|&s| s.abs() > 0.1));

        // 2. Server-muted (`server_muted = true`, local `mic_muted = false`) ->
        // ZERO frames transmitted to SFU.
        *lock_unpoisoned(&mute_deafen) = (false, false, true);
        for i in 0..5 {
            mic_tx.send_drop_oldest(loud(2_000 + i * 10_000)).unwrap();
        }
        let blocked = tokio::time::timeout(Duration::from_millis(80), sfu_rx.recv()).await;
        assert!(
            blocked.is_err(),
            "zero microphone audio frames may be transmitted while server_muted == true"
        );

        // 3. Server-unmuted while local `mic_muted` remained `false` -> audio resumes immediately.
        *lock_unpoisoned(&mute_deafen) = (false, false, false);
        mic_tx.send_drop_oldest(loud(100_000)).unwrap();
        let resumed = tokio::time::timeout(Duration::from_secs(1), sfu_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(resumed.samples().iter().any(|&s| s.abs() > 0.1));

        // 4. Locally muted (`mic_muted = true`) + server-muted -> server-unmuted ->
        // local mute stays enforced (only silence, never live speech).
        *lock_unpoisoned(&mute_deafen) = (true, false, true);
        mic_tx.send_drop_oldest(loud(110_000)).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(60), sfu_rx.recv())
                .await
                .is_err(),
            "server_muted must still block all frames when also locally muted"
        );
        *lock_unpoisoned(&mute_deafen) = (true, false, false);
        mic_tx.send_drop_oldest(loud(120_000)).unwrap();
        let muted_out = tokio::time::timeout(Duration::from_secs(1), sfu_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(
            muted_out.samples().iter().all(|&s| s == 0.0),
            "locally muted target must remain muted after server-unmute"
        );

        drop(mic_tx);
        let _ = tokio::time::timeout(Duration::from_secs(1), pump).await;
    }

    #[tokio::test]
    async fn participant_disconnected_resets_applied_and_reinstalls_rejoin_key_zero() {
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let mut state = RtcState::new(HardwareCapabilities::default());
        let mut rt = test_active_call_runtime();
        let mock_sess = test_mock_session();
        let installed_keys = Arc::clone(&mock_sess.installed_keys);
        rt.session = Some(Box::new(mock_sess));

        let bob = ("@bob:localhost:8008".to_owned(), "BDEV".to_owned());
        rt.members.push(test_call_member(&bob.0, &bob.1));
        rt.key_ring
            .reconcile_peers(std::slice::from_ref(&bob))
            .unwrap();
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            user_id: bob.0.clone(),
            device_id: bob.1.clone(),
            display_name: Some("Bob".to_owned()),
        });

        let (evt_tx, _evt_rx) = flume::bounded(16);
        let shared_mixer = Arc::new(SharedMixerGains::default());
        let mut limiter = SoundboardRateLimiter::default();
        let mut active = Some(rt);

        // Initial delivery of our local key to Bob.
        let room_id = active.as_ref().unwrap().room_id.clone();
        send_pending_local_keys(&room_id, &mut active.as_mut().unwrap().key_ring, &sig).await;
        assert_eq!(sig.sent_keys.lock().unwrap().len(), 1);
        sig.sent_keys.lock().unwrap().clear();

        // First-ever remote key from Bob (index 0) installs into KeyProvider, but does NOT
        // trigger a redundant resend of our just-delivered local key.
        let bob_key_initial = EncryptionKeysPayload {
            room_id: Some("!r:localhost:8008".to_owned()),
            call_id: ROOM_CALL_ID.to_owned(),
            device_id: bob.1.clone(),
            sent_ts: Some(1_000),
            keys: vec![crate::EncodedMediaKey {
                index: 0,
                key: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    [0x21_u8; 32],
                ),
            }],
        };
        handle_signalling_event(
            SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: bob.0.clone(),
                payload: bob_key_initial,
            },
            &mut state,
            &mut active,
            &sig,
            &evt_tx,
        )
        .await;
        assert!(active
            .as_ref()
            .unwrap()
            .key_ring
            .remote_keys_applied(&bob.0, &bob.1));
        assert!(
            sig.sent_keys.lock().unwrap().is_empty(),
            "first-ever remote key must not cause a 1-hop resend of our already-delivered key"
        );
        assert_eq!(installed_keys.lock().unwrap().len(), 1);

        // Bob disconnects from LiveKit without a MembersSnapshot removal.
        handle_transport_event(
            TransportEvent::ParticipantDisconnected {
                participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            },
            &mut state,
            &mut active,
            &sig,
            &shared_mixer,
            &mut limiter,
            &evt_tx,
            false,
        )
        .await;
        assert!(
            !active
                .as_ref()
                .unwrap()
                .key_ring
                .remote_keys_applied(&bob.0, &bob.1),
            "ParticipantDisconnected must clear applied_to_sfu so reconnect reinstalls cleanly"
        );

        // Bob rejoins the SFU with brand-new bytes at key_index = 0.
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: "@bob:localhost:8008:BDEV".to_owned(),
            user_id: bob.0.clone(),
            device_id: bob.1.clone(),
            display_name: Some("Bob".to_owned()),
        });
        installed_keys.lock().unwrap().clear();
        let bob_key_rejoin = EncryptionKeysPayload {
            room_id: Some("!r:localhost:8008".to_owned()),
            call_id: ROOM_CALL_ID.to_owned(),
            device_id: bob.1.clone(),
            sent_ts: Some(2_000),
            keys: vec![crate::EncodedMediaKey {
                index: 0,
                key: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    [0x99_u8; 32],
                ),
            }],
        };
        handle_signalling_event(
            SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: bob.0.clone(),
                payload: bob_key_rejoin,
            },
            &mut state,
            &mut active,
            &sig,
            &evt_tx,
        )
        .await;
        assert!(active
            .as_ref()
            .unwrap()
            .key_ring
            .remote_keys_applied(&bob.0, &bob.1));
        assert_eq!(
            *installed_keys.lock().unwrap(),
            vec![("@bob:localhost:8008:BDEV".to_owned(), 0)]
        );
        assert_eq!(
            sig.sent_keys.lock().unwrap().len(),
            1,
            "rejoin with changed key bytes at index 0 must resend our active local key"
        );
    }

    #[test]
    fn mic_gate_stage_telemetry_stays_silent_when_testing_mic_suppresses_transmit() {
        let mut tel = MicGateStageTelemetry::default();
        let scream = ratrix_media::AudioLevel {
            rms: 0.4,
            peak: 0.84,
            rms_dbfs: -8.0,
            peak_dbfs: -1.5,
        };
        let decision_transmit = true;
        let testing_mic = true;
        tel.record(scream, decision_transmit && !testing_mic);
        assert!(!tel.last_gate_open);
        assert_eq!(tel.last_raw_peak_dbfs, -1.5);
        assert_eq!(tel.last_post_gate_rms_dbfs, ratrix_media::SILENCE_DBFS);
        assert_eq!(tel.last_post_gate_peak_dbfs, ratrix_media::SILENCE_DBFS);
        assert_eq!(tel.window_post_gate_peak_dbfs, ratrix_media::SILENCE_DBFS);
    }

    #[tokio::test]
    async fn listen_only_join_succeeds_when_mic_capture_fails_and_playback_stays_live() {
        use crate::traits::{
            AudioDeviceStopper, LocalAudioDevice, LocalMicSession, LocalPlaybackSession,
        };
        use ratrix_media::frame_channel;

        struct NoMicAudioDevice {
            playback_started: Arc<AtomicBool>,
        }
        struct NoopStopper;
        impl AudioDeviceStopper for NoopStopper {
            fn signal_stop(&self) {}
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                Box::pin(async {})
            }
        }
        impl LocalAudioDevice for NoMicAudioDevice {
            async fn start_mic_capture(
                &self,
                _channels: AudioChannels,
            ) -> Result<LocalMicSession, RtcError> {
                Err(RtcError::AudioDevice(
                    "no default input audio device available".to_owned(),
                ))
            }
            async fn start_playback_output(&self) -> Result<LocalPlaybackSession, RtcError> {
                self.playback_started.store(true, Ordering::Release);
                let (tx, _rx) = frame_channel(4);
                Ok(LocalPlaybackSession::new(tx, Box::new(NoopStopper)))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:matrix.org".to_owned(),
            device_id: "ALICE1".to_owned(),
            ..Default::default()
        });
        let jwt = Arc::new(MockJwt);
        let tr = Arc::new(MockTransport::default());
        let playback_started = Arc::new(AtomicBool::new(false));
        let audio = Arc::new(NoMicAudioDevice {
            playback_started: Arc::clone(&playback_started),
        });
        let probe = Arc::new(StaticHardwareProbe(HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        }));

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            jwt,
            tr,
            audio,
            probe,
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!voice:matrix.org".to_owned(),
        });

        let mut connected_state = None;
        for _ in 0..20 {
            match tokio::time::timeout(Duration::from_secs(2), bridge.evt_rx.recv_async()).await {
                Ok(Ok(RtcEvent::StateChanged(st))) => {
                    if st.connection == CallConnectionState::Connected {
                        connected_state = Some(st);
                        break;
                    }
                    assert!(
                        !matches!(st.connection, CallConnectionState::Failed(_)),
                        "missing mic must NOT fail call join: {:?}",
                        st.connection
                    );
                }
                Ok(Ok(_)) => {}
                other => panic!("unexpected event while joining listen-only: {other:?}"),
            }
        }

        let st = connected_state.expect("call must connect in listen-only mode");
        assert!(playback_started.load(Ordering::Acquire));
        assert_eq!(
            st.mic_unavailable_warning.as_deref(),
            Some("No microphone detected (joined listen-only)")
        );

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[test]
    fn watch_race_decisions_resubscribe_requested_tracks_and_gate_manual_audio() {
        let bob = "@bob:localhost:BDEV".to_owned();
        let key = (bob.clone(), "TR_VID_1".to_owned());
        let mut published = HashMap::<String, BTreeSet<String>>::new();
        published
            .entry(bob.clone())
            .or_default()
            .insert("TR_VID_1".to_owned());
        let requested = BTreeSet::from([key.clone()]);
        let none = BTreeSet::new();
        assert!(should_resubscribe_after_late_video_unsubscribe(
            &requested, &none, &published, &bob, "TR_VID_1"
        ));
        // Stop Watching won the race (explicitly unsubscribed): leave it off.
        assert!(!should_resubscribe_after_late_video_unsubscribe(
            &requested,
            &BTreeSet::from([key.clone()]),
            &published,
            &bob,
            "TR_VID_1"
        ));
        // Not requested, or no longer published: leave it off.
        assert!(!should_resubscribe_after_late_video_unsubscribe(
            &none, &none, &published, &bob, "TR_VID_1"
        ));
        assert!(!should_resubscribe_after_late_video_unsubscribe(
            &requested,
            &none,
            &HashMap::new(),
            &bob,
            "TR_VID_1"
        ));

        assert!(should_subscribe_published_screenshare_audio(
            true, false, false
        ));
        assert!(should_subscribe_published_screenshare_audio(
            false, false, true
        ));
        assert!(!should_subscribe_published_screenshare_audio(
            false, false, false
        ));
        assert!(!should_subscribe_published_screenshare_audio(
            true, true, true
        ));
        assert!(participant_is_watching_remote_video(
            &HashMap::new(),
            &requested,
            &bob
        ));
        assert!(!participant_is_watching_remote_video(
            &HashMap::new(),
            &requested,
            "@carol:localhost:CDEV"
        ));
    }

    type WatchRaceCalls = Arc<StdMutex<Vec<(String, String, bool)>>>;

    /// Records `set_remote_track_subscribed` and, like LiveKit, answers `subscribed = true` with a
    /// `Remote*TrackSubscribed` event (`*SAUD*` track ids are screenshare audio).
    struct WatchRaceSession {
        local_id: String,
        calls: WatchRaceCalls,
        evt_tx: flume::Sender<TransportEvent>,
    }

    impl RtcTransportSession for WatchRaceSession {
        fn local_identity(&self) -> &str {
            &self.local_id
        }
        fn is_e2ee_enabled(&self) -> bool {
            false
        }
        fn is_data_encryption_enabled(&self) -> bool {
            false
        }
        fn set_participant_key<'a>(
            &'a self,
            _: &'a str,
            _: u8,
            _: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
        fn ratchet_local_key<'a>(
            &'a self,
            _: u8,
            _: &'a [u8],
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
            Box::pin(async { Ok(()) })
        }
        fn publish_microphone(
            &mut self,
            _: VoiceProfile,
        ) -> Pin<Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>>
        {
            let (tx, _rx) = frame_channel::<RawAudioFrame>(4);
            Box::pin(async move { Ok(tx) })
        }
        fn set_microphone_muted(
            &mut self,
            _: bool,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_microphone(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn publish_screenshare_video(
            &mut self,
            _: ScreenshareVideoPublishSpec,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_screenshare_video(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn publish_screenshare_audio(
            &mut self,
            _: ScreenshareAudioPublishSpec,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn unpublish_screenshare_audio(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn set_remote_track_subscribed<'a>(
            &'a self,
            participant_id: &'a str,
            track_id: &'a str,
            subscribed: bool,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
            self.calls.lock().unwrap().push((
                participant_id.to_owned(),
                track_id.to_owned(),
                subscribed,
            ));
            let tx = self.evt_tx.clone();
            let pid = participant_id.to_owned();
            let tid = track_id.to_owned();
            Box::pin(async move {
                if subscribed {
                    let ev = if tid.contains("SAUD") {
                        let (_ftx, frx) = frame_channel::<RawAudioFrame>(2);
                        TransportEvent::RemoteAudioTrackSubscribed {
                            participant_id: pid,
                            track_id: tid,
                            role: AudioTrackRole::ScreenShareAudio,
                            frames: frx,
                        }
                    } else {
                        let (_ftx, frx) = frame_channel::<RawVideoFrame>(2);
                        TransportEvent::RemoteVideoTrackSubscribed {
                            participant_id: pid,
                            track_id: tid,
                            frames: frx,
                        }
                    };
                    let _ = tx.send_async(ev).await;
                }
                Ok(())
            })
        }
        fn collect_stats(
            &self,
        ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>>
        {
            Box::pin(async { Ok(RawTransportStats::default()) })
        }
        fn send_encrypted_data(
            &self,
            _: String,
            _: Vec<u8>,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
        fn disconnect(
            &mut self,
        ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
            Box::pin(async { Ok(()) })
        }
    }

    struct WatchRaceTransport {
        calls: WatchRaceCalls,
        evt_tx: StdMutex<Option<flume::Sender<TransportEvent>>>,
    }

    impl RtcTransport for WatchRaceTransport {
        async fn connect(
            &self,
            req: ConnectRequest,
        ) -> Result<
            (
                Box<dyn RtcTransportSession>,
                flume::Receiver<TransportEvent>,
            ),
            RtcError,
        > {
            let (tx, rx) = flume::bounded(32);
            *self.evt_tx.lock().unwrap() = Some(tx.clone());
            Ok((
                Box::new(WatchRaceSession {
                    local_id: req.local_sfu_identity.clone(),
                    calls: Arc::clone(&self.calls),
                    evt_tx: tx,
                }),
                rx,
            ))
        }
    }

    async fn wait_for_rtc_state<F>(rx: &flume::Receiver<RtcEvent>, what: &str, pred: F)
    where
        F: Fn(&crate::state::RtcState) -> bool,
    {
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = rx.recv_async().await {
                    if pred(&st) {
                        break;
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for: {what}"));
    }

    async fn wait_for_calls<F>(calls: &WatchRaceCalls, what: &str, pred: F)
    where
        F: Fn(&[(String, String, bool)]) -> bool,
    {
        tokio::time::timeout(Duration::from_secs(2), async {
            while !pred(&calls.lock().unwrap()) {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for: {what}"));
    }

    /// Starts an actor with `auto_watch_screenshares = false`, joins, connects `bob`, and publishes
    /// `TR_VID_1`. Returns the bridge, actor task, transport event sender, and call log.
    async fn start_manual_watch_call_with_bob_share() -> (
        crate::protocol::RtcUiBridge,
        JoinHandle<()>,
        flume::Sender<TransportEvent>,
        WatchRaceCalls,
        String,
    ) {
        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let calls: WatchRaceCalls = Arc::new(StdMutex::new(Vec::new()));
        let tr = Arc::new(WatchRaceTransport {
            calls: Arc::clone(&calls),
            evt_tx: StdMutex::new(None),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };
        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            sig,
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(Arc::new(UnavailableScreenshareProvider)),
        ));

        bridge.send(RtcCommand::SetAutoWatchScreenshares(false));
        wait_for_rtc_state(&bridge.evt_rx, "auto_watch=false", |st| {
            !st.auto_watch_screenshares
        })
        .await;
        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        wait_for_rtc_state(&bridge.evt_rx, "connected", |st| {
            st.connection == CallConnectionState::Connected
        })
        .await;

        let tr_tx = tr.evt_tx.lock().unwrap().clone().unwrap();
        let bob = "@bob:localhost:8008:BDEV".to_owned();
        tr_tx
            .send_async(TransportEvent::ParticipantConnected {
                participant_id: bob.clone(),
                display_name: Some("Bob".to_owned()),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_VID_1".to_owned(),
            })
            .await
            .unwrap();
        wait_for_rtc_state(&bridge.evt_rx, "bob share published, unsubscribed", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| p.has_screenshare_video && !p.screenshare_video_subscribed)
        })
        .await;
        (bridge, task, tr_tx, calls, bob)
    }

    fn count_calls(calls: &[(String, String, bool)], tid: &str, subscribed: bool) -> usize {
        calls
            .iter()
            .filter(|(_, t, s)| t == tid && *s == subscribed)
            .count()
    }

    #[tokio::test]
    async fn actor_rapid_stop_watching_then_watch_with_late_unsubscribe_auto_resubscribes() {
        let (bridge, task, tr_tx, calls, bob) = start_manual_watch_call_with_bob_share().await;
        let watch = |subscribed| RtcCommand::SetRemoteScreenshareWatching {
            participant_id: bob.clone(),
            video_track_id: "TR_VID_1".to_owned(),
            subscribed,
        };

        bridge.send(watch(true));
        wait_for_calls(&calls, "first watch", |c| {
            count_calls(c, "TR_VID_1", true) == 1
        })
        .await;
        // Rapid Stop Watching -> Watch Stream before the SFU confirms the unsubscribe.
        bridge.send(watch(false));
        wait_for_calls(&calls, "stop watching", |c| {
            count_calls(c, "TR_VID_1", false) == 1
        })
        .await;
        bridge.send(watch(true));
        wait_for_calls(&calls, "second watch", |c| {
            count_calls(c, "TR_VID_1", true) == 2
        })
        .await;

        // The unsubscribe triggered by Stop Watching lands late, after the second Watch Stream.
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackUnsubscribed {
                participant_id: bob.clone(),
                track_id: "TR_VID_1".to_owned(),
            })
            .await
            .unwrap();

        wait_for_calls(&calls, "auto-resubscribe after late unsubscribe", |c| {
            count_calls(c, "TR_VID_1", true) == 3
        })
        .await;
        wait_for_rtc_state(&bridge.evt_rx, "video re-attached", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| p.screenshare_video_subscribed)
        })
        .await;

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_manual_viewer_watching_video_subscribes_screenshare_audio_published_mid_share() {
        let (bridge, task, tr_tx, calls, bob) = start_manual_watch_call_with_bob_share().await;
        bridge.send(RtcCommand::SetRemoteScreenshareWatching {
            participant_id: bob.clone(),
            video_track_id: "TR_VID_1".to_owned(),
            subscribed: true,
        });
        wait_for_rtc_state(&bridge.evt_rx, "manual watch subscribed video", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| p.screenshare_video_subscribed)
        })
        .await;

        // Bob enables system audio mid-share while auto_watch_screenshares == false.
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_SAUD_1".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();

        wait_for_rtc_state(&bridge.evt_rx, "mid-share audio subscribed", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| p.has_screenshare_audio && p.screenshare_audio_subscribed)
        })
        .await;
        assert_eq!(count_calls(&calls.lock().unwrap(), "TR_SAUD_1", true), 1);
        assert_eq!(count_calls(&calls.lock().unwrap(), "TR_SAUD_1", false), 0);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_tray_video_pause_unsubscribes_video_only_and_resumes_on_restore() {
        let (bridge, task, tr_tx, calls, bob) = start_manual_watch_call_with_bob_share().await;
        // Bob also publishes screenshare audio while user watches the stream.
        tr_tx
            .send_async(TransportEvent::RemoteAudioTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_SAUD_1".to_owned(),
                role: AudioTrackRole::ScreenShareAudio,
            })
            .await
            .unwrap();
        bridge.send(RtcCommand::SetRemoteScreenshareWatching {
            participant_id: bob.clone(),
            video_track_id: "TR_VID_1".to_owned(),
            subscribed: true,
        });
        wait_for_rtc_state(&bridge.evt_rx, "watching video and audio", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| p.screenshare_video_subscribed && p.screenshare_audio_subscribed)
        })
        .await;
        let vid_sub_before = count_calls(&calls.lock().unwrap(), "TR_VID_1", true);
        let aud_unsub_before = count_calls(&calls.lock().unwrap(), "TR_SAUD_1", false);

        // Close to tray -> unsubscribes ONLY remote video; screenshare audio stays subscribed.
        bridge.send(RtcCommand::SetTrayVideoPaused(true));
        wait_for_calls(&calls, "TR_VID_1 unsubscribed for tray", |c| {
            count_calls(c, "TR_VID_1", false) == 1
        })
        .await;
        assert_eq!(
            count_calls(&calls.lock().unwrap(), "TR_SAUD_1", false),
            aud_unsub_before,
            "closing to tray must never unsubscribe screenshare audio"
        );
        // Simulate SFU confirming the unsubscribe; `!tray_video_paused` guard prevents resubscribe.
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackUnsubscribed {
                participant_id: bob.clone(),
                track_id: "TR_VID_1".to_owned(),
            })
            .await
            .unwrap();
        wait_for_rtc_state(&bridge.evt_rx, "video paused for tray", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| !p.screenshare_video_subscribed && p.screenshare_audio_subscribed)
        })
        .await;
        assert_eq!(
            count_calls(&calls.lock().unwrap(), "TR_VID_1", true),
            vid_sub_before,
            "late unsubscribe guard must not resubscribe video while hidden in tray"
        );

        // Restore from tray -> auto-resubscribes still-published video.
        bridge.send(RtcCommand::SetTrayVideoPaused(false));
        wait_for_rtc_state(&bridge.evt_rx, "video resumed after tray", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| p.screenshare_video_subscribed && p.screenshare_audio_subscribed)
        })
        .await;
        assert_eq!(
            count_calls(&calls.lock().unwrap(), "TR_VID_1", true),
            vid_sub_before + 1
        );

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_tray_video_pause_defers_new_auto_watch_and_drops_unpublished() {
        let (bridge, task, tr_tx, calls, bob) = start_manual_watch_call_with_bob_share().await;
        // Switch auto_watch_screenshares ON, then hide to tray before new video tracks publish.
        bridge.send(RtcCommand::SetAutoWatchScreenshares(true));
        wait_for_rtc_state(&bridge.evt_rx, "auto_watch=true", |st| {
            st.auto_watch_screenshares
        })
        .await;

        bridge.send(RtcCommand::SetTrayVideoPaused(true));
        bridge.send(RtcCommand::TrimForTray);
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_STALE".to_owned(),
            })
            .await
            .unwrap();
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_LIVE".to_owned(),
            })
            .await
            .unwrap();
        wait_for_rtc_state(&bridge.evt_rx, "bob published new tracks", |st| {
            st.participants.get(&bob).is_some_and(|p| {
                p.screenshare_video_track_ids
                    .contains(&"TR_STALE".to_owned())
                    && p.screenshare_video_track_ids
                        .contains(&"TR_LIVE".to_owned())
            })
        })
        .await;
        assert_eq!(count_calls(&calls.lock().unwrap(), "TR_STALE", true), 0);
        assert_eq!(count_calls(&calls.lock().unwrap(), "TR_LIVE", true), 0);

        // Bob unpublishes TR_STALE while Ratrix is still hidden in tray.
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackUnpublished {
                participant_id: bob.clone(),
                track_id: "TR_STALE".to_owned(),
            })
            .await
            .unwrap();
        wait_for_rtc_state(&bridge.evt_rx, "stale unpublished", |st| {
            st.participants.get(&bob).is_some_and(|p| {
                !p.screenshare_video_track_ids
                    .contains(&"TR_STALE".to_owned())
                    && p.screenshare_video_track_ids
                        .contains(&"TR_LIVE".to_owned())
            })
        })
        .await;

        // Restoring from tray must subscribe TR_LIVE and never attempt TR_STALE.
        bridge.send(RtcCommand::SetTrayVideoPaused(false));
        wait_for_calls(&calls, "TR_LIVE subscribed on restore", |c| {
            count_calls(c, "TR_LIVE", true) == 1
        })
        .await;
        assert_eq!(count_calls(&calls.lock().unwrap(), "TR_STALE", true), 0);
        assert_eq!(count_calls(&calls.lock().unwrap(), "TR_LIVE", true), 1);

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn actor_rapid_tray_close_reopen_resubscribes_auto_watched_video_after_late_unsubscribe()
    {
        let (bridge, task, tr_tx, calls, bob) = start_manual_watch_call_with_bob_share().await;
        // Enable auto-watch, then publish a fresh track so it is auto-subscribed without ever
        // being added via manual `SetRemoteScreenshareWatching`. (`TR_VID_1` was already marked
        // unsubscribed while `auto_watch_screenshares` was false.)
        bridge.send(RtcCommand::SetAutoWatchScreenshares(true));
        wait_for_rtc_state(&bridge.evt_rx, "auto_watch=true", |st| {
            st.auto_watch_screenshares
        })
        .await;
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackPublished {
                participant_id: bob.clone(),
                track_id: "TR_VID_AUTO".to_owned(),
            })
            .await
            .unwrap();
        // `WatchRaceSession::set_remote_track_subscribed(true)` automatically emits
        // `RemoteVideoTrackSubscribed`, so wait for that single auto-subscription to complete.
        wait_for_rtc_state(&bridge.evt_rx, "auto-watched video subscribed", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| p.screenshare_video_subscribed)
        })
        .await;
        let vid_sub_before = count_calls(&calls.lock().unwrap(), "TR_VID_AUTO", true);
        assert_eq!(vid_sub_before, 1);

        // Rapid close-to-tray -> reopen BEFORE the SFU confirms the unsubscribe.
        bridge.send(RtcCommand::SetTrayVideoPaused(true));
        wait_for_calls(&calls, "TR_VID_AUTO paused for tray", |c| {
            count_calls(c, "TR_VID_AUTO", false) == 1
        })
        .await;
        bridge.send(RtcCommand::SetTrayVideoPaused(false));
        wait_for_calls(&calls, "TR_VID_AUTO resumed immediately on reopen", |c| {
            count_calls(c, "TR_VID_AUTO", true) == vid_sub_before + 1
        })
        .await;

        // Now the stale unsubscribe from close-to-tray lands late; actor must resubscribe even
        // though the track originated from auto-watch rather than manual watch.
        tr_tx
            .send_async(TransportEvent::RemoteVideoTrackUnsubscribed {
                participant_id: bob.clone(),
                track_id: "TR_VID_AUTO".to_owned(),
            })
            .await
            .unwrap();
        wait_for_calls(
            &calls,
            "TR_VID_AUTO resubscribed after late unsubscribe",
            |c| count_calls(c, "TR_VID_AUTO", true) == vid_sub_before + 2,
        )
        .await;
        wait_for_rtc_state(&bridge.evt_rx, "auto-watched video back live", |st| {
            st.participants
                .get(&bob)
                .is_some_and(|p| p.screenshare_video_subscribed)
        })
        .await;

        bridge.send(RtcCommand::LeaveCall);
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn schedule_delayed_heap_trim_preserves_later_deadline_and_merges_scope() {
        let mut slot: DelayedHeapTrimSlot = None;
        schedule_delayed_heap_trim(&mut slot, Duration::from_secs(5), HeapTrimScope::ActiveCall);
        let (first_sleep, first_scope) = slot.as_ref().expect("slot armed");
        let first_deadline = first_sleep.deadline();
        assert_eq!(*first_scope, HeapTrimScope::ActiveCall);

        // Shorter delay must NOT pull the deadline earlier, while upgrading scope to IdleOrTray.
        schedule_delayed_heap_trim(
            &mut slot,
            Duration::from_millis(500),
            HeapTrimScope::IdleOrTray,
        );
        let (second_sleep, second_scope) = slot.as_ref().expect("slot still armed");
        assert_eq!(second_sleep.deadline(), first_deadline);
        assert_eq!(*second_scope, HeapTrimScope::IdleOrTray);

        // Longer delay MUST extend the deadline while preserving the merged IdleOrTray scope.
        schedule_delayed_heap_trim(
            &mut slot,
            Duration::from_secs(10),
            HeapTrimScope::ActiveCall,
        );
        let (third_sleep, third_scope) = slot.as_ref().expect("slot extended");
        assert!(third_sleep.deadline() > first_deadline);
        assert_eq!(*third_scope, HeapTrimScope::IdleOrTray);
    }

    #[tokio::test]
    async fn msc4140_delayed_leave_cadence_cancel_on_leave_and_fallback_to_120s_ttl() {
        // 1. Verify exact Layer 1 & Layer 2 timing invariants.
        assert_eq!(DELAYED_LEAVE_TIMEOUT_MS, 15_000);
        assert_eq!(DELAYED_LEAVE_HEARTBEAT_SECS, 5);
        assert_eq!(
            resolve_membership_ttl_and_renewal(true),
            (1_800_000, Duration::from_secs(900))
        );
        assert_eq!(
            resolve_membership_ttl_and_renewal(false),
            (120_000, Duration::from_secs(60))
        );
        assert_eq!(CALL_RETRACTION_FLUSH_TIMEOUT, Duration::from_millis(1_500));

        #[derive(Clone)]
        struct SequenceSignalling {
            supports_msc4140: bool,
            schedule_returns: Option<String>,
            events: Arc<StdMutex<Vec<String>>>,
            published_expires: Arc<StdMutex<Vec<u64>>>,
        }

        impl SequenceSignalling {
            fn new(supports_msc4140: bool, schedule_returns: Option<&str>) -> Self {
                Self {
                    supports_msc4140,
                    schedule_returns: schedule_returns.map(str::to_owned),
                    events: Arc::new(StdMutex::new(Vec::new())),
                    published_expires: Arc::new(StdMutex::new(Vec::new())),
                }
            }
        }

        impl MatrixRtcSignalling for SequenceSignalling {
            async fn local_identity(&self) -> Result<(String, String), RtcError> {
                Ok(("@alice:hs".to_owned(), "ADEV".to_owned()))
            }
            async fn discover_livekit_foci(&self) -> Result<Vec<LivekitFocusSpec>, RtcError> {
                Ok(vec![LivekitFocusSpec {
                    alias: "!voice:hs".to_owned(),
                    service_url: "https://lk.example.org".to_owned(),
                }])
            }
            async fn fetch_room_members(
                &self,
                _room_id: &str,
            ) -> Result<Vec<CallMemberRecord>, RtcError> {
                Ok(vec![])
            }
            async fn publish_membership(
                &self,
                _room_id: &str,
                _foci_preferred: Vec<LivekitFocusSpec>,
                _created_ts_ms: Option<u64>,
                expires_ms: u64,
            ) -> Result<(), RtcError> {
                self.published_expires.lock().unwrap().push(expires_ms);
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("publish:{expires_ms}"));
                Ok(())
            }
            async fn clear_membership(&self, room_id: &str) -> Result<(), RtcError> {
                self.events.lock().unwrap().push(format!("clear:{room_id}"));
                Ok(())
            }
            async fn supports_delayed_leave(&self) -> bool {
                self.supports_msc4140
            }
            async fn schedule_delayed_leave(
                &self,
                _room_id: &str,
                delay_ms: u64,
            ) -> Result<Option<String>, RtcError> {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("schedule:{delay_ms}"));
                Ok(self.schedule_returns.clone())
            }
            async fn restart_delayed_leave(&self, delay_id: &str) -> Result<(), RtcError> {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("restart:{delay_id}"));
                Ok(())
            }
            async fn cancel_delayed_leave(&self, delay_id: &str) -> Result<(), RtcError> {
                self.events
                    .lock()
                    .unwrap()
                    .push(format!("cancel:{delay_id}"));
                Ok(())
            }
            async fn request_openid_token(&self) -> Result<OpenIdTokenPayload, RtcError> {
                Ok(OpenIdTokenPayload {
                    access_token: "tok".to_owned(),
                    token_type: "Bearer".to_owned(),
                    matrix_server_name: "hs".to_owned(),
                    expires_in: 3600,
                })
            }
            async fn send_encrypted_call_keys(
                &self,
                _room_id: &str,
                _recipients: &[(String, String)],
                _payload: &EncryptionKeysPayload,
            ) -> Result<Vec<(String, String)>, RtcError> {
                Ok(vec![])
            }
            async fn subscribe_signalling_events(
                &self,
                _room_id: &str,
            ) -> Result<SignallingSubscription, RtcError> {
                let (_tx, rx) = flume::bounded(4);
                Ok(SignallingSubscription::new(rx, None))
            }
        }

        let spawn_test_actor = |sig: Arc<SequenceSignalling>| {
            let (bridge, endpoints) = create_rtc_bridge();
            let (_vtx, vrx) = frame_channel(1);
            let share_provider = Arc::new(ChannelScreenshareProvider::new(vrx, None));
            let task = tokio::spawn(run_rtc_actor(
                endpoints,
                sig,
                Arc::new(MockJwt),
                Arc::new(MockTransport::default()),
                Arc::new(crate::traits::NullAudioDevice),
                Arc::new(StaticHardwareProbe(HardwareCapabilities::default())),
                RtcActorOptions::with_screenshare(share_provider),
            ));
            (bridge, task)
        };

        // 2. Supported MSC4140: publishes 30-min call.member FIRST, schedules 15s delayed leave
        //    immediately AFTER, and cancels + clears on LeaveCall.
        let sig_ok = Arc::new(SequenceSignalling::new(true, Some("delay-42")));
        let (bridge, actor_task) = spawn_test_actor(Arc::clone(&sig_ok));
        bridge.send(RtcCommand::JoinCall {
            room_id: "!voice:hs".to_owned(),
        });
        wait_for_rtc_state(&bridge.evt_rx, "MSC4140 call connected", |st| {
            st.connection == CallConnectionState::Connected
        })
        .await;
        {
            let evs = sig_ok.events.lock().unwrap();
            assert_eq!(evs[0], "publish:1800000");
            assert_eq!(evs[1], "schedule:15000");
        }
        bridge.send(RtcCommand::LeaveCall);
        wait_for_rtc_state(&bridge.evt_rx, "MSC4140 call left", |st| {
            st.connection == CallConnectionState::Idle
        })
        .await;
        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), actor_task).await;
        {
            let evs = sig_ok.events.lock().unwrap();
            assert!(evs.iter().any(|e| e == "cancel:delay-42"));
            assert!(evs.iter().any(|e| e == "clear:!voice:hs"));
        }

        // 3. Unsupported MSC4140 (`/versions` false): publishes 120 s fallback TTL directly,
        //    skips schedule_delayed_leave completely, and flushes clear on Shutdown while in-call.
        let sig_no = Arc::new(SequenceSignalling::new(false, None));
        let (bridge2, actor_task2) = spawn_test_actor(Arc::clone(&sig_no));
        bridge2.send(RtcCommand::JoinCall {
            room_id: "!voice:hs".to_owned(),
        });
        wait_for_rtc_state(&bridge2.evt_rx, "fallback call connected", |st| {
            st.connection == CallConnectionState::Connected
        })
        .await;
        assert_eq!(*sig_no.published_expires.lock().unwrap(), vec![120_000]);
        assert!(
            !sig_no
                .events
                .lock()
                .unwrap()
                .iter()
                .any(|e| e.starts_with("schedule:")),
            "must not probe schedule_delayed_leave when /versions reports unsupported"
        );
        // Shutdown directly while in-call MUST flush clear_membership!
        bridge2.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_secs(2), actor_task2)
            .await
            .expect("shutdown while in-call finishes within budget")
            .expect("actor join");
        assert!(sig_no
            .events
            .lock()
            .unwrap()
            .iter()
            .any(|e| e == "clear:!voice:hs"));

        // 4. Runtime fallback: `/versions` advertised true, but schedule_delayed_leave returns
        //    Ok(None) (404 / M_UNRECOGNIZED / M_UNSUPPORTED_ROOM_VERSION). Call MUST succeed and
        //    tighten published TTL from 1_800_000 down to 120_000 ms!
        let sig_fb = Arc::new(SequenceSignalling::new(true, None));
        let (bridge3, actor_task3) = spawn_test_actor(Arc::clone(&sig_fb));
        bridge3.send(RtcCommand::JoinCall {
            room_id: "!voice:hs".to_owned(),
        });
        wait_for_rtc_state(&bridge3.evt_rx, "runtime fallback connected", |st| {
            st.connection == CallConnectionState::Connected
        })
        .await;
        assert_eq!(
            *sig_fb.published_expires.lock().unwrap(),
            vec![1_800_000, 120_000]
        );
        bridge3.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), actor_task3).await;

        // 5. Idle shutdown triggers ZERO retraction network calls (0 ms idle shutdown overhead).
        let sig_idle = Arc::new(SequenceSignalling::new(true, Some("unused")));
        let (bridge4, actor_task4) = spawn_test_actor(Arc::clone(&sig_idle));
        bridge4.send(RtcCommand::Shutdown);
        tokio::time::timeout(Duration::from_millis(500), actor_task4)
            .await
            .expect("idle shutdown must be immediate")
            .expect("idle actor join");
        assert!(sig_idle.events.lock().unwrap().is_empty());
    }

    #[test]
    fn next_membership_renewal_params_keeps_created_ts_and_strictly_increases_expires() {
        let t0 = 1_770_000_000_000u64;
        let ttl = FALLBACK_MEMBERSHIP_EXPIRES_MS;
        let (ts0, exp0) = next_membership_renewal_params(t0, t0, ttl);
        let (ts1, exp1) = next_membership_renewal_params(t0, t0 + 60_000, ttl);
        let (ts2, exp2) = next_membership_renewal_params(t0, t0 + 120_000, ttl);
        let (ts3, exp3) = next_membership_renewal_params(t0, t0 + 180_000, ttl);
        let (ts_1h, exp_1h) = next_membership_renewal_params(t0, t0 + 3_600_000, ttl);

        assert_eq!((ts0, exp0), (t0, 120_000));
        assert_eq!((ts1, exp1), (t0, 180_000));
        assert_eq!((ts2, exp2), (t0, 240_000));
        assert_eq!((ts3, exp3), (t0, 300_000));
        assert_eq!((ts_1h, exp_1h), (t0, 3_720_000));
        assert!(exp0 < exp1 && exp1 < exp2 && exp2 < exp3 && exp3 < exp_1h);
    }

    #[tokio::test]
    async fn members_snapshot_omitting_connected_sfu_peer_does_not_ratchet_or_evict() {
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let mut state = RtcState::new(HardwareCapabilities::default());
        let mut rt = test_active_call_runtime();
        let mock_sess = test_mock_session();
        let installed_keys = Arc::clone(&mock_sess.installed_keys);
        rt.session = Some(Box::new(mock_sess));

        let fleptor_uid = "@fleptor:matrix.org";
        let fleptor_dev = "FDEV";
        let fleptor_pid = format!("{fleptor_uid}:{fleptor_dev}");
        rt.key_ring.ensure_known_peer(fleptor_uid, fleptor_dev);
        rt.key_ring.ingest_remote_keys(
            fleptor_uid,
            fleptor_dev,
            vec![(0, zeroize::Zeroizing::new(vec![0x5A; 32]))],
        );
        rt.key_ring
            .mark_remote_keys_applied(fleptor_uid, fleptor_dev);
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: fleptor_pid.clone(),
            user_id: fleptor_uid.to_owned(),
            device_id: fleptor_dev.to_owned(),
            display_name: Some("Fleptor".to_owned()),
        });

        let (evt_tx, _evt_rx) = flume::bounded(16);
        let mut active = Some(rt);

        // Deliver a Matrix MembersSnapshot that omits `@fleptor` (e.g. expired/stale state event)
        // while `@fleptor` is still actively connected in LiveKit `state.participants`.
        handle_signalling_event(
            SignallingEvent::MembersSnapshot {
                room_id: "!r:localhost:8008".to_owned(),
                members: vec![test_call_member("@alice:localhost:8008", "ADEV")],
            },
            &mut state,
            &mut active,
            &sig,
            &evt_tx,
        )
        .await;

        let rt = active.as_ref().unwrap();
        assert_eq!(
            rt.key_ring.local_key_index(),
            0,
            "connected SFU peer omitted from MembersSnapshot must NOT trigger a phantom ratchet"
        );
        assert_eq!(rt.key_ring.expected_peer_count(), 1);
        assert!(
            rt.key_ring.peer_has_remote_keys(fleptor_uid, fleptor_dev),
            "@fleptor remote keys must stay intact while connected in LiveKit"
        );
        assert!(
            installed_keys
                .lock()
                .unwrap()
                .iter()
                .all(|(id, _)| id != &rt.local_sfu_identity),
            "session.ratchet_local_key must not be called for a connected SFU peer"
        );
    }

    #[tokio::test]
    async fn multi_peer_participant_connected_with_expired_members_preserves_index_zero_and_no_eviction(
    ) {
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let mut state = RtcState::new(HardwareCapabilities::default());
        let mut rt = test_active_call_runtime();
        let mock_sess = test_mock_session();
        let installed_keys = Arc::clone(&mock_sess.installed_keys);
        rt.session = Some(Box::new(mock_sess));
        rt.members = vec![test_call_member("@alice:localhost:8008", "ADEV")];

        let (evt_tx, _evt_rx) = flume::bounded(32);
        let shared_mixer = Arc::new(SharedMixerGains::default());
        let mut limiter = SoundboardRateLimiter::default();
        let mut active = Some(rt);

        let p1 = ("@bob:matrix.org".to_owned(), "BDEV".to_owned());
        let p2 = ("@carol:matrix.org".to_owned(), "CDEV".to_owned());

        handle_transport_event(
            TransportEvent::ParticipantConnected {
                participant_id: format!("{}:{}", p1.0, p1.1),
                display_name: Some("Bob".to_owned()),
            },
            &mut state,
            &mut active,
            &sig,
            &shared_mixer,
            &mut limiter,
            &evt_tx,
            false,
        )
        .await;

        handle_transport_event(
            TransportEvent::ParticipantConnected {
                participant_id: format!("{}:{}", p2.0, p2.1),
                display_name: Some("Carol".to_owned()),
            },
            &mut state,
            &mut active,
            &sig,
            &shared_mixer,
            &mut limiter,
            &evt_tx,
            false,
        )
        .await;

        handle_signalling_event(
            SignallingEvent::MembersSnapshot {
                room_id: "!r:localhost:8008".to_owned(),
                members: vec![test_call_member("@alice:localhost:8008", "ADEV")],
            },
            &mut state,
            &mut active,
            &sig,
            &evt_tx,
        )
        .await;

        let rt = active.as_ref().unwrap();
        assert_eq!(
            rt.key_ring.local_key_index(),
            0,
            "multi-peer connect + local-only snapshot must keep local_key_index at 0"
        );
        assert_eq!(
            rt.key_ring.expected_peer_count(),
            2,
            "neither P1 nor P2 may be evicted while connected in LiveKit"
        );
        assert!(
            installed_keys
                .lock()
                .unwrap()
                .iter()
                .all(|(id, _)| id != &rt.local_sfu_identity),
            "transport active sender index must not be desynced or ratcheted"
        );

        let sent = sig.sent_keys.lock().unwrap();
        let p1_indices: Vec<u8> = sent
            .iter()
            .filter(|(_, recipients, _)| recipients.contains(&p1))
            .map(|(_, _, idx)| *idx)
            .collect();
        let p2_indices: Vec<u8> = sent
            .iter()
            .filter(|(_, recipients, _)| recipients.contains(&p2))
            .map(|(_, _, idx)| *idx)
            .collect();
        assert_eq!(
            p1_indices,
            vec![0],
            "P1 must receive active sender index [0]"
        );
        assert_eq!(
            p2_indices,
            vec![0],
            "P2 must receive active sender index [0]"
        );
    }

    #[tokio::test]
    async fn late_sfu_connect_after_pre_sfu_members_snapshot_resends_local_key() {
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let mut state = RtcState::new(HardwareCapabilities::default());
        let mut rt = test_active_call_runtime();
        rt.session = Some(Box::new(test_mock_session()));

        let p1 = ("@bob:matrix.org".to_owned(), "BDEV".to_owned());
        let (evt_tx, _evt_rx) = flume::bounded(16);
        let shared_mixer = Arc::new(SharedMixerGains::default());
        let mut limiter = SoundboardRateLimiter::default();
        let mut active = Some(rt);

        // 1. Pre-SFU Matrix MembersSnapshot delivers our local key to P1.
        handle_signalling_event(
            SignallingEvent::MembersSnapshot {
                room_id: "!r:localhost:8008".to_owned(),
                members: vec![test_call_member(&p1.0, &p1.1)],
            },
            &mut state,
            &mut active,
            &sig,
            &evt_tx,
        )
        .await;
        assert_eq!(sig.sent_keys.lock().unwrap().len(), 1);
        assert!(sig.sent_keys.lock().unwrap()[0].1.contains(&p1));
        sig.sent_keys.lock().unwrap().clear();

        // 2. P1 subsequently connects to LiveKit SFU -> must receive our local key again so any
        //    pre-SFU to-device drop/race heals immediately.
        handle_transport_event(
            TransportEvent::ParticipantConnected {
                participant_id: format!("{}:{}", p1.0, p1.1),
                display_name: Some("Bob".to_owned()),
            },
            &mut state,
            &mut active,
            &sig,
            &shared_mixer,
            &mut limiter,
            &evt_tx,
            false,
        )
        .await;

        let sent = sig.sent_keys.lock().unwrap();
        assert_eq!(
            sent.len(),
            1,
            "P1 must receive local key again on SFU connect"
        );
        assert!(sent[0].1.contains(&p1));
        assert_eq!(sent[0].2, 0);
    }

    #[tokio::test]
    async fn bounded_missing_key_recovery_republishes_resends_and_resets_on_lock() {
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let p1 = ("@bob:matrix.org".to_owned(), "BDEV".to_owned());
        let p1_pid = format!("{}:{}", p1.0, p1.1);
        // Mock room state contains only P1 (local Alice is missing -> triggers call.member republish).
        *sig.initial_members.lock().unwrap() = vec![test_call_member(&p1.0, &p1.1)];

        let mut state = RtcState::new(HardwareCapabilities::default());
        let mut rt = test_active_call_runtime();
        rt.session = Some(Box::new(test_mock_session()));
        rt.key_ring.ensure_known_peer(&p1.0, &p1.1);
        rt.key_ring.mark_delivered(std::slice::from_ref(&p1), 0);
        state.reduce_internal_event(RtcInternalEvent::RemoteParticipantConnected {
            participant_id: p1_pid.clone(),
            user_id: p1.0.clone(),
            device_id: p1.1.clone(),
            display_name: Some("Bob".to_owned()),
        });

        let (evt_tx, _evt_rx) = flume::bounded(32);
        let shared_mixer = Arc::new(SharedMixerGains::default());
        let mut limiter = SoundboardRateLimiter::default();
        let mut active = Some(rt);

        // Inject MissingKey error for P1.
        handle_transport_event(
            TransportEvent::E2eeTrackStateChanged {
                participant_id: p1_pid.clone(),
                track_id: "TR_AUDIO".to_owned(),
                encrypted_ok: false,
                state_label: "MissingKey".to_owned(),
            },
            &mut state,
            &mut active,
            &sig,
            &shared_mixer,
            &mut limiter,
            &evt_tx,
            false,
        )
        .await;
        assert!(matches!(
            state.telemetry.e2ee_status,
            CallE2eeStatus::NegotiatingKeys {
                keys_installed: 0,
                expected_peers: 1
            }
        ));

        let t0 = *active
            .as_ref()
            .unwrap()
            .e2ee_error_since
            .get(&p1_pid)
            .expect("error timestamp recorded");
        let now_unix = now_ms();

        // t0 + 2 s: below 3 s threshold -> no recovery yet.
        assert!(
            !maybe_run_e2ee_recovery_tick(
                active.as_mut().unwrap(),
                &mut state,
                &sig,
                &evt_tx,
                t0 + Duration::from_secs(2),
                now_unix + 2_000,
            )
            .await
        );
        assert_eq!(sig.published.load(Ordering::SeqCst), 0);
        assert!(sig.sent_keys.lock().unwrap().is_empty());

        // t0 + 3 s: Attempt 1 runs -> republishes local call.member & re-sends local key to P1.
        assert!(
            maybe_run_e2ee_recovery_tick(
                active.as_mut().unwrap(),
                &mut state,
                &sig,
                &evt_tx,
                t0 + Duration::from_secs(3),
                now_unix + 3_000,
            )
            .await
        );
        assert_eq!(sig.published.load(Ordering::SeqCst), 1);
        assert_eq!(sig.sent_keys.lock().unwrap().len(), 1);
        assert!(sig.sent_keys.lock().unwrap()[0].1.contains(&p1));
        assert_eq!(active.as_ref().unwrap().e2ee_recovery_state.unwrap().0, 1);

        // t0 + 8 s: below 6 s second backoff -> skipped.
        assert!(
            !maybe_run_e2ee_recovery_tick(
                active.as_mut().unwrap(),
                &mut state,
                &sig,
                &evt_tx,
                t0 + Duration::from_secs(8),
                now_unix + 8_000,
            )
            .await
        );
        assert_eq!(sig.published.load(Ordering::SeqCst), 1);

        // t0 + 9 s (3 + 6): Attempt 2 runs.
        assert!(
            maybe_run_e2ee_recovery_tick(
                active.as_mut().unwrap(),
                &mut state,
                &sig,
                &evt_tx,
                t0 + Duration::from_secs(9),
                now_unix + 9_000,
            )
            .await
        );
        assert_eq!(sig.published.load(Ordering::SeqCst), 2);
        assert_eq!(sig.sent_keys.lock().unwrap().len(), 2);
        assert_eq!(active.as_ref().unwrap().e2ee_recovery_state.unwrap().0, 2);

        // t0 + 20 s: below 12 s third backoff -> skipped.
        assert!(
            !maybe_run_e2ee_recovery_tick(
                active.as_mut().unwrap(),
                &mut state,
                &sig,
                &evt_tx,
                t0 + Duration::from_secs(20),
                now_unix + 20_000,
            )
            .await
        );
        assert_eq!(sig.published.load(Ordering::SeqCst), 2);

        // t0 + 21 s (3 + 6 + 12): Attempt 3 runs (final attempt).
        assert!(
            maybe_run_e2ee_recovery_tick(
                active.as_mut().unwrap(),
                &mut state,
                &sig,
                &evt_tx,
                t0 + Duration::from_secs(21),
                now_unix + 21_000,
            )
            .await
        );
        assert_eq!(sig.published.load(Ordering::SeqCst), 3);
        assert_eq!(sig.sent_keys.lock().unwrap().len(), 3);
        assert_eq!(active.as_ref().unwrap().e2ee_recovery_state.unwrap().0, 3);

        // t0 + 60 s: capped at 3 attempts per stuck episode -> no 4th attempt.
        assert!(
            !maybe_run_e2ee_recovery_tick(
                active.as_mut().unwrap(),
                &mut state,
                &sig,
                &evt_tx,
                t0 + Duration::from_secs(60),
                now_unix + 60_000,
            )
            .await
        );
        assert_eq!(sig.published.load(Ordering::SeqCst), 3);
        assert_eq!(sig.sent_keys.lock().unwrap().len(), 3);

        // P1's remote key arrives, followed by E2eeTrackStateChanged(Ok) -> resets cleanly to
        // Locked and clears `e2ee_recovery_state` and `e2ee_error_since`.
        let p1_key = EncryptionKeysPayload {
            room_id: Some("!r:localhost:8008".to_owned()),
            call_id: ROOM_CALL_ID.to_owned(),
            device_id: p1.1.clone(),
            sent_ts: Some(5_000),
            keys: vec![crate::EncodedMediaKey {
                index: 0,
                key: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    [0x77_u8; 32],
                ),
            }],
        };
        handle_signalling_event(
            SignallingEvent::EncryptedCallKeysReceived {
                sender_user_id: p1.0.clone(),
                payload: p1_key,
            },
            &mut state,
            &mut active,
            &sig,
            &evt_tx,
        )
        .await;
        handle_transport_event(
            TransportEvent::E2eeTrackStateChanged {
                participant_id: p1_pid.clone(),
                track_id: "TR_AUDIO".to_owned(),
                encrypted_ok: true,
                state_label: "Ok".to_owned(),
            },
            &mut state,
            &mut active,
            &sig,
            &shared_mixer,
            &mut limiter,
            &evt_tx,
            false,
        )
        .await;

        assert_eq!(
            state.telemetry.e2ee_status,
            CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 1,
            }
        );
        let rt = active.as_ref().unwrap();
        assert!(
            rt.e2ee_recovery_state.is_none(),
            "e2ee_recovery_state must reset to None once Locked"
        );
        assert!(rt.e2ee_error_since.is_empty());
        assert!(rt.e2ee_track_errors.is_empty());
    }

    #[tokio::test]
    async fn update_screenshare_audio_filter_updates_active_stopper_in_place_without_video_restart()
    {
        struct FilterTrackingAudioStopper {
            updates: Arc<StdMutex<Vec<ratrix_media::ScreenshareAudioFilter>>>,
            stops: Arc<AtomicUsize>,
        }
        impl ScreenshareCaptureStopper for FilterTrackingAudioStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let stops = Arc::clone(&self.stops);
                Box::pin(async move {
                    stops.fetch_add(1, Ordering::SeqCst);
                })
            }

            fn update_audio_filter(&self, filter: &ratrix_media::ScreenshareAudioFilter) {
                self.updates.lock().unwrap().push(filter.clone());
            }
        }

        struct LiveFilterProvider {
            start_capture_calls: Arc<AtomicUsize>,
            audio_updates: Arc<StdMutex<Vec<ratrix_media::ScreenshareAudioFilter>>>,
            audio_stops: Arc<AtomicUsize>,
            video_txs: Arc<StdMutex<Vec<FrameSender<RawVideoFrame>>>>,
            audio_txs: Arc<StdMutex<Vec<FrameSender<RawAudioFrame>>>>,
        }
        impl ScreenshareCaptureProvider for LiveFilterProvider {
            async fn start_capture(
                &self,
                _plan: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                self.start_capture_calls.fetch_add(1, Ordering::SeqCst);
                let (vtx, vrx) = frame_channel(4);
                let (atx, arx) = frame_channel(4);
                self.video_txs.lock().unwrap().push(vtx);
                self.audio_txs.lock().unwrap().push(atx);
                Ok(
                    CapturedScreenshareStreams::new(vrx, Some(arx), None).with_audio_stopper(Some(
                        Box::new(FilterTrackingAudioStopper {
                            updates: Arc::clone(&self.audio_updates),
                            stops: Arc::clone(&self.audio_stops),
                        }),
                    )),
                )
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let start_capture_calls = Arc::new(AtomicUsize::new(0));
        let audio_updates = Arc::new(StdMutex::new(Vec::new()));
        let audio_stops = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(LiveFilterProvider {
            start_capture_calls: Arc::clone(&start_capture_calls),
            audio_updates: Arc::clone(&audio_updates),
            audio_stops: Arc::clone(&audio_stops),
            video_txs: Arc::new(StdMutex::new(Vec::new())),
            audio_txs: Arc::new(StdMutex::new(Vec::new())),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(provider),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!r:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .expect("connected");

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: true,
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.active_screenshare.is_some() && st.local_screenshare_audio_active {
                        break;
                    }
                }
            }
        })
        .await
        .expect("screenshare + audio active");

        assert_eq!(start_capture_calls.load(Ordering::SeqCst), 1);

        // Live mid-stream filter update: switches to IncludeApps(["firefox", "spotify"])
        // without restarting video capture or stopping the audio stream.
        let next_filter = ratrix_media::ScreenshareAudioFilter::include(["firefox", "spotify"]);
        bridge.send(RtcCommand::UpdateScreenshareAudioFilter(
            next_filter.clone(),
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.screenshare_audio_filter == next_filter {
                        break;
                    }
                }
            }
        })
        .await
        .expect("filter state updated");

        // Wait briefly for the effect to execute on the actor loop.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if !audio_updates.lock().unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("stopper received live audio filter update");

        assert_eq!(
            audio_updates.lock().unwrap().as_slice(),
            &[next_filter],
            "audio stopper must receive exact sanitized filter"
        );
        assert_eq!(
            start_capture_calls.load(Ordering::SeqCst),
            1,
            "video capture must NOT be restarted on audio filter update"
        );
        assert_eq!(
            audio_stops.load(Ordering::SeqCst),
            0,
            "audio capture must NOT be torn down on live filter update"
        );

        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }

    #[tokio::test]
    async fn dual_share_live_layout_swap_solo_replace_and_slot_status_without_restarting_video() {
        use ratrix_media::{
            DualShareConfig, DualShareFocusMode, DualShareLayout, DualShareSlot,
            DualShareSlotStatus, PipCorner, PipScale,
        };

        type LayoutUpdates = Arc<StdMutex<Vec<(DualShareLayout, DualShareFocusMode, bool)>>>;
        type SlotReplaces = Arc<StdMutex<Vec<(DualShareSlot, Option<String>)>>>;
        type SlotStatusSenderSlot =
            Arc<StdMutex<Option<flume::Sender<(DualShareSlotStatus, DualShareSlotStatus)>>>>;

        struct DualTrackingStopper {
            layout_updates: LayoutUpdates,
            slot_replaces: SlotReplaces,
            stops: Arc<AtomicUsize>,
        }
        impl ScreenshareCaptureStopper for DualTrackingStopper {
            fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
                let stops = Arc::clone(&self.stops);
                Box::pin(async move {
                    stops.fetch_add(1, Ordering::SeqCst);
                })
            }
            fn update_dual_share_state(
                &self,
                layout: DualShareLayout,
                focus_mode: DualShareFocusMode,
                swapped: bool,
            ) {
                self.layout_updates
                    .lock()
                    .unwrap()
                    .push((layout, focus_mode, swapped));
            }
            fn replace_dual_share_slot(
                &self,
                slot: DualShareSlot,
                target_id: Option<String>,
                _fps: u32,
            ) -> Pin<Box<dyn Future<Output = Result<Option<String>, RtcError>> + Send + '_>>
            {
                let replaces = Arc::clone(&self.slot_replaces);
                Box::pin(async move {
                    replaces.lock().unwrap().push((slot, target_id.clone()));
                    Ok(Some("Replaced App".to_owned()))
                })
            }
        }

        struct DualLiveProvider {
            start_calls: Arc<AtomicUsize>,
            layout_updates: LayoutUpdates,
            slot_replaces: SlotReplaces,
            stops: Arc<AtomicUsize>,
            status_tx: SlotStatusSenderSlot,
            video_txs: Arc<StdMutex<Vec<FrameSender<RawVideoFrame>>>>,
        }
        impl ScreenshareCaptureProvider for DualLiveProvider {
            async fn start_capture(
                &self,
                _plan: &ResolvedScreensharePlan,
            ) -> Result<CapturedScreenshareStreams, RtcError> {
                self.start_calls.fetch_add(1, Ordering::SeqCst);
                let (vtx, vrx) = frame_channel(4);
                self.video_txs.lock().unwrap().push(vtx);
                let (st_tx, st_rx) = flume::bounded(8);
                *self.status_tx.lock().unwrap() = Some(st_tx);
                Ok(CapturedScreenshareStreams::new(
                    vrx,
                    None,
                    Some(Box::new(DualTrackingStopper {
                        layout_updates: Arc::clone(&self.layout_updates),
                        slot_replaces: Arc::clone(&self.slot_replaces),
                        stops: Arc::clone(&self.stops),
                    })),
                )
                .with_dual_slot_status(Some(st_rx)))
            }
        }

        let (bridge, endpoints) = create_rtc_bridge();
        let sig = Arc::new(MockSignalling {
            user_id: "@alice:localhost:8008".to_owned(),
            device_id: "ADEV".to_owned(),
            ..Default::default()
        });
        let tr = Arc::new(MockTransport::default());
        let start_calls = Arc::new(AtomicUsize::new(0));
        let layout_updates = Arc::new(StdMutex::new(Vec::new()));
        let slot_replaces = Arc::new(StdMutex::new(Vec::new()));
        let stops = Arc::new(AtomicUsize::new(0));
        let status_tx = Arc::new(StdMutex::new(None));
        let provider = Arc::new(DualLiveProvider {
            start_calls: Arc::clone(&start_calls),
            layout_updates: Arc::clone(&layout_updates),
            slot_replaces: Arc::clone(&slot_replaces),
            stops: Arc::clone(&stops),
            status_tx: Arc::clone(&status_tx),
            video_txs: Arc::new(StdMutex::new(Vec::new())),
        });
        let caps = HardwareCapabilities {
            gpus: vec![],
            encoders: vec![software_fallback_encoder()],
            ..Default::default()
        };

        let task = tokio::spawn(run_rtc_actor(
            endpoints,
            Arc::clone(&sig),
            Arc::new(MockJwt),
            Arc::clone(&tr),
            Arc::new(crate::traits::NullAudioDevice),
            Arc::new(StaticHardwareProbe(caps)),
            RtcActorOptions::with_screenshare(provider),
        ));

        bridge.send(RtcCommand::JoinCall {
            room_id: "!dual:localhost:8008".to_owned(),
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.connection == CallConnectionState::Connected {
                        break;
                    }
                }
            }
        })
        .await
        .expect("connected");

        bridge.send(RtcCommand::StartScreenshare(ScreenshareConfig {
            include_system_audio: false,
            dual_share: DualShareConfig {
                enabled: true,
                layout: DualShareLayout::SideBySide,
                focus_mode: DualShareFocusMode::Composite,
                swapped: false,
                slot_a_target_id: Some("window:1:Firefox".to_owned()),
                slot_b_target_id: Some("window:2:Code".to_owned()),
                slot_a_label: Some("Firefox".to_owned()),
                slot_b_label: Some("Code".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }));
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st
                        .active_screenshare
                        .as_ref()
                        .is_some_and(|s| s.config.dual_share.enabled)
                    {
                        break;
                    }
                }
            }
        })
        .await
        .expect("dual screenshare active");

        // Live layout switch + swap + solo + slot replacement -> ZERO capture/video publish restart.
        let pip = DualShareLayout::PictureInPicture {
            corner: PipCorner::BottomLeft,
            scale: PipScale::Medium,
        };
        bridge.send(RtcCommand::UpdateDualShareLayout(pip));
        bridge.send(RtcCommand::SwapDualShareSlots);
        bridge.send(RtcCommand::SetDualShareSolo(DualShareFocusMode::SoloB));
        bridge.send(RtcCommand::ReplaceDualShareSlot {
            slot: DualShareSlot::SlotB,
            target_id: Some("window:3:Terminal".to_owned()),
            label: Some("Terminal".to_owned()),
        });

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if layout_updates.lock().unwrap().len() >= 3
                    && !slot_replaces.lock().unwrap().is_empty()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("all live dual updates delivered to stopper");

        assert_eq!(
            start_calls.load(Ordering::SeqCst),
            1,
            "live dual layout/swap/solo/replace MUST NOT restart capture"
        );
        assert_eq!(
            stops.load(Ordering::SeqCst),
            0,
            "live dual updates MUST NOT tear down capture"
        );
        assert_eq!(
            layout_updates.lock().unwrap().as_slice(),
            &[
                (pip, DualShareFocusMode::Composite, false),
                (pip, DualShareFocusMode::Composite, true),
                (pip, DualShareFocusMode::SoloB, true),
            ]
        );
        assert_eq!(
            slot_replaces.lock().unwrap().as_slice(),
            &[(DualShareSlot::SlotB, Some("window:3:Terminal".to_owned()))]
        );

        // Compositor slot status transition propagates cleanly into RtcState.
        status_tx
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .send((
                DualShareSlotStatus::Active,
                DualShareSlotStatus::PausedMinimized,
            ))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st
                        .active_screenshare
                        .as_ref()
                        .is_some_and(|s| s.config.dual_share.slot_b_status.is_paused())
                    {
                        break;
                    }
                }
            }
        })
        .await
        .expect("paused slot status propagated to RtcState");

        // StopScreenshare tears down stopper exactly once and clears active_screenshare.
        bridge.send(RtcCommand::StopScreenshare);
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Ok(RtcEvent::StateChanged(st)) = bridge.evt_rx.recv_async().await {
                    if st.active_screenshare.is_none() {
                        break;
                    }
                }
            }
        })
        .await
        .expect("dual share stopped");

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if stops.load(Ordering::SeqCst) == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dual stopper torn down once");

        bridge.send(RtcCommand::Shutdown);
        let _ = tokio::time::timeout(Duration::from_secs(2), task).await;
    }
}
