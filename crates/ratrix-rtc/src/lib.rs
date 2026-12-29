//! MatrixRTC (MSC4143/MSC4195) call coordination, `StudioPure`/`Balanced` voice profiles,
//! LiveKit per-participant AES-GCM E2EE, granular screenshare publishing, and `cpal` audio I/O.
//!
//! Strictly targets Linux and Windows desktop platforms with `MIT OR Apache-2.0` dependencies,
//! `unsafe_code = "forbid"`, zero macOS code, and zero `#[cfg(unix)]`.

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

#[cfg(not(feature = "matrix-signalling"))]
use ratrix_core as _;

pub mod actor;
#[cfg(feature = "audio-io")]
pub mod audio_io;
pub mod encoder;
pub mod error;
#[cfg(feature = "matrix-signalling")]
pub mod jwt;
#[cfg(feature = "livekit-transport")]
pub mod livekit_transport;
#[cfg(feature = "matrix-signalling")]
pub mod matrix_signalling;
pub mod mixer;
pub mod protocol;
pub mod signalling;
pub mod soundboard;
#[cfg(feature = "audio-io")]
pub mod soundboard_output;
pub mod state;
pub mod telemetry;
#[cfg(any(feature = "livekit-transport", feature = "matrix-signalling"))]
pub mod tls;
pub mod traits;
pub mod voice;

pub use actor::{
    run_rtc_actor, CapturedScreenshareAudio, CapturedScreenshareStreams,
    ChannelScreenshareProvider, NoopPttBackend, RtcActorOptions, ScreenshareCaptureProvider,
    ScreenshareCaptureStopper, UnavailableScreenshareProvider,
};
#[cfg(feature = "audio-io")]
pub use audio_io::{
    enumerate_cpal_audio_devices, is_native_pipewire_audio_active, validate_mic_input_gain,
    AudioDeviceSelection, CpalAudioDevice, DEFAULT_MIC_INPUT_GAIN, MIC_INPUT_GAIN_MAX,
    MIC_INPUT_GAIN_MIN,
};
pub use encoder::{
    classify_screenshare_update, compatible_backends_for_codec, default_bitrate_bps,
    reconcile_hardware_with_runtime_encoders, validate_screenshare_config, FrameRatePreset,
    ResolutionPreset, ResolvedScreensharePlan, ScreenshareConfig, ScreenshareUpdateKind,
    MAX_SCREENSHARE_BITRATE_BPS, MIN_SCREENSHARE_BITRATE_BPS,
};
pub use error::{RtcError, RtcValidationError};
#[cfg(feature = "matrix-signalling")]
pub use jwt::ReqwestJwtExchanger;
#[cfg(feature = "livekit-transport")]
pub use livekit_transport::{
    build_screenshare_audio_publish_options, build_screenshare_audio_source_options,
    build_screenshare_video_publish_options, probe_livekit_runtime_encoders, LiveKitTransport,
};
#[cfg(feature = "matrix-signalling")]
pub use matrix_signalling::MatrixSdkSignalling;
pub use mixer::{
    apply_gain_f32, canonical_participant_volume_key, f32_to_i16_clamped, f32_to_i16_into,
    sanitize_participant_gain, scale_pcm_i16_in_place, scale_pcm_i16_saturating, soft_limit_sample,
    AtomicGainSlot, AudioMixer, AudioStreamKind, AudioTrackRole, MixerGainInput, MixerInput,
    ParticipantAudioState, ParticipantGainSlots, ParticipantVolumeOverride,
    DEFAULT_PARTICIPANT_VOLUME, MAX_PARTICIPANT_VOLUME, MAX_PARTICIPANT_VOLUME_OVERRIDES,
    MIN_PARTICIPANT_VOLUME, VOLUME_DEFAULT_EPSILON,
};
pub use protocol::{
    create_rtc_bridge, RtcCommand, RtcEffect, RtcEvent, RtcInternalEvent, RtcReduceOutcome,
    RtcRoomModerationEvent, RtcUiBridge, RtcWorkerEndpoints, RTC_COMMAND_CHANNEL_CAPACITY,
    RTC_EVENT_CHANNEL_CAPACITY, RTC_INTERNAL_EVENT_CAPACITY,
};
pub use ratrix_media::{
    build_dual_share_audio_filter, resolve_slot_audio_app_id, AudioAppEntry, DualShareAudioPairing,
    DualShareConfig, DualShareFocusMode, DualShareLayout, DualShareSlot, DualShareSlotStatus,
    PipCorner, PipScale, ScreenshareAudioFilter, ScreenshareAudioFilterMode,
};
pub use signalling::{
    build_well_known_client_urls, derive_sfu_identity, detect_same_user_call_takeover,
    elect_active_focus, extract_jwt_subject, extract_safe_matrix_errcode,
    find_active_other_own_devices, format_call_member_state_key, is_encryption_keys_to_device_type,
    is_msc4140_unsupported_response, is_valid_livekit_service_url, is_valid_livekit_sfu_url,
    parse_rtc_transports_json, parse_sfu_identity, parse_well_known_livekit_foci,
    resolve_authoritative_member_created_ts, should_fallback_to_legacy_sfu_payload,
    validate_sfu_token_request, CallMemberRecord, EncodedMediaKey, EncryptionKeysPayload,
    LivekitFocusSpec, Msc4195SfuTokenRequest, OpenIdTokenPayload, ParticipantKeyRing,
    RemoteParticipantKey, SfuMemberClaim, SfuTokenRequest, SfuTokenResponse,
    ALT_ENCRYPTION_KEYS_TO_DEVICE_TYPE, CALL_MEMBER_EVENT_TYPE, DEFAULT_MATRIX_RTC_SLOT_ID,
    ENCRYPTION_KEYS_TO_DEVICE_TYPE, LIVEKIT_KEY_RING_SIZE, LOCAL_E2EE_KEY_RING_SIZE,
    MAX_ENCRYPTION_KEYS_PER_PAYLOAD, ORG_ENCRYPTION_KEYS_TO_DEVICE_TYPE, ROOM_CALL_ID,
    RTC_ENCRYPTION_KEY_TO_DEVICE_TYPE,
};
pub use soundboard::{
    evaluate_incoming_soundboard_packet, sender_audio_key, validate_soundboard_volume,
    SoundboardPlayPayload, SoundboardRateLimiter, SoundboardRejectReason,
    DEFAULT_SOUNDBOARD_BURST_TOKENS, DEFAULT_SOUNDBOARD_REFILL_PER_SEC,
    MAX_SOUNDBOARD_PAYLOAD_BYTES, MAX_SOUNDBOARD_VOLUME, MIN_SOUNDBOARD_VOLUME,
    SOUNDBOARD_DATA_TOPIC,
};
#[cfg(feature = "audio-io")]
pub use soundboard_output::{SoundboardPlaybackHandle, SoundboardReverseTap};
pub use state::{
    CallConnectionState, CallTakeoverPrompt, ParticipantState, RtcState,
    CALL_ACTIVE_ON_OTHER_DEVICE_WARNING, CALL_MOVED_TO_OTHER_DEVICE_NOTICE,
};
pub use telemetry::{CallE2eeStatus, CallTelemetry, RawTransportStats, TelemetryAggregator};
#[cfg(any(feature = "livekit-transport", feature = "matrix-signalling"))]
pub use tls::ensure_rustls_crypto_provider;
pub use traits::{
    AudioDeviceStopper, ConnectRequest, LocalAudioDevice, LocalMicSession, LocalPlaybackSession,
    MatrixRtcSignalling, NullAudioDevice, RtcTransport, RtcTransportSession,
    ScreenshareAudioPublishSpec, ScreenshareVideoPublishSpec, SfuJwtExchanger, SignallingEvent,
    SignallingSubscription, TransportEvent,
};
pub use voice::{
    classify_audio_device_error, encode_mic_test_signal, parse_mic_test_signal, MicTestSignal,
    SmoothGateProcessor, VoiceGate, VoiceGateDecision, VoiceInputMode, VoiceProfile,
    VoiceProfileParams, BALANCED_DEFAULT_BITRATE_BPS, DEFAULT_PTT_RELEASE_DELAY_MS,
    DEFAULT_VAD_AUTO_SENSITIVITY, DEFAULT_VAD_HOLDOVER_MS, DEFAULT_VAD_THRESHOLD_DBFS,
    MAX_MIC_TEST_PAYLOAD_BYTES, MIC_TEST_DATA_TOPIC, STUDIO_PURE_DEFAULT_BITRATE_BPS,
    STUDIO_PURE_MIN_BITRATE_BPS, VAD_AUTO_SENSITIVITY_MARGIN_DB, VAD_AUTO_THRESHOLD_MAX_DBFS,
    VAD_AUTO_THRESHOLD_MIN_DBFS, VAD_GATE_FADE_MS, VAD_HIGH_ENERGY_OVERRIDE_DB,
    VAD_HIGH_ENERGY_OVERRIDE_FRAMES, VAD_HOLD_HYSTERESIS_DB, VAD_NEURAL_HOLD_PROB,
    VAD_NEURAL_OPEN_PROB, VAD_ONSET_CONFIRM_FRAMES, VAD_PRE_ROLL_FRAMES,
};
