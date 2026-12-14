//! `livekit` (`0.13`) implementation of [`RtcTransport`] and [`RtcTransportSession`] with
//! per-participant AES-GCM frame + data-channel E2EE (`KeyProvider`).

use std::{
    collections::{BTreeSet, HashMap},
    future::Future,
    pin::Pin,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use futures_util::StreamExt;
use livekit::{
    e2ee::{
        key_provider::{KeyProvider, KeyProviderOptions},
        E2eeOptions, EncryptionType,
    },
    id::{ParticipantIdentity, TrackSid},
    options::{
        AudioEncoding, DegradationPreference, TrackPublishOptions, VideoCodec as LkVideoCodec,
        VideoEncoderBackend, VideoEncoding,
    },
    prelude::{
        LocalAudioTrack, LocalTrack, LocalVideoTrack, Participant, RemoteTrack, Room, RoomEvent,
        RoomOptions, TrackSource,
    },
    webrtc::{
        audio_frame::AudioFrame,
        audio_source::{native::NativeAudioSource, AudioSourceOptions, RtcAudioSource},
        audio_stream::native::NativeAudioStream,
        native::yuv_helper,
        stats::RtcStats,
        video_frame::{BoxVideoBuffer, I420Buffer, VideoBuffer, VideoFrame, VideoRotation},
        video_source::{
            native::NativeVideoSource, RtcVideoSource, VideoResolution as WebRtcVideoResolution,
        },
        video_stream::native::NativeVideoStream,
    },
    DataPacket, DataPacketKind,
};
use ratrix_media::{
    frame_channel, AudioChannels, EncoderBackend, FrameReceiver, FrameSender, PixelFormat,
    RawAudioFrame, RawVideoFrame, VideoCodec, CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    DEFAULT_AUDIO_QUEUE_CAPACITY, DEFAULT_VIDEO_QUEUE_CAPACITY,
};
use tokio::{sync::Mutex as TokioMutex, task::JoinHandle};
use zeroize::Zeroizing;

use crate::{
    encoder::ResolvedScreensharePlan,
    error::RtcError,
    mixer::{f32_to_i16_into, AudioTrackRole},
    signalling::LIVEKIT_KEY_RING_SIZE,
    telemetry::RawTransportStats,
    tls::ensure_rustls_crypto_provider,
    traits::{
        ConnectRequest, RtcTransport, RtcTransportSession, ScreenshareAudioPublishSpec,
        ScreenshareVideoPublishSpec, TransportEvent,
    },
    voice::VoiceProfile,
};

use std::sync::Mutex as StdMutex;

const SCREENSHARE_AUDIO_BITRATE_BPS: u64 = 128_000;
const AUDIO_CHUNK_FRAMES_10MS: usize = (CANONICAL_AUDIO_SAMPLE_RATE_HZ as usize) / 100; // 480 frames = 10 ms
const LIVEKIT_TEARDOWN_TIMEOUT: Duration = Duration::from_secs(3);
const DATA_PUBLISH_TIMEOUT: Duration = Duration::from_secs(5);
const MIN_FRAME_TIMESTAMP_STEP_US: i64 = 1_000;

/// Queries `libwebrtc` for the video encoder backends compiled and available in this runtime.
pub fn probe_livekit_runtime_encoders() -> Vec<EncoderBackend> {
    let mut out = Vec::new();
    for backend in VideoEncoderBackend::list_available() {
        let mapped = match backend {
            VideoEncoderBackend::Nvenc => Some(EncoderBackend::Nvenc),
            VideoEncoderBackend::Vaapi => Some(EncoderBackend::Vaapi),
            VideoEncoderBackend::Software => Some(EncoderBackend::Software),
            #[cfg(target_os = "windows")]
            VideoEncoderBackend::Hardware => Some(EncoderBackend::MediaFoundation),
            #[cfg(not(target_os = "windows"))]
            VideoEncoderBackend::Hardware => None,
            _ => None,
        };
        if let Some(enc) = mapped {
            if !out.contains(&enc) {
                out.push(enc);
            }
        }
    }
    if !out.contains(&EncoderBackend::Software) {
        out.push(EncoderBackend::Software);
    }
    out
}

/// Builds LiveKit [`TrackPublishOptions`] for screenshare video publishing.
///
/// Screenshare tracks always force single-layer encoding (`simulcast: false`) so `libwebrtc`
/// never spins up duplicate parallel CPU `OpenH264` encoders.
pub fn build_screenshare_video_publish_options(
    plan: &ResolvedScreensharePlan,
) -> TrackPublishOptions {
    let cfg = &plan.config;
    TrackPublishOptions {
        source: TrackSource::Screenshare,
        video_codec: map_video_codec(cfg.codec),
        simulcast: false,
        video_encoding: Some(VideoEncoding {
            max_bitrate: cfg.max_bitrate_bps,
            max_framerate: cfg.fps.as_f64(),
        }),
        video_encoder: map_encoder_backend(plan.selected_encoder.backend),
        degradation_preference: Some(DegradationPreference::MaintainResolution),
        ..Default::default()
    }
}

/// Builds LiveKit [`AudioSourceOptions`] for system/desktop screenshare audio.
///
/// Explicitly disables voice-centric DSP (AEC / NS / AGC) so game, music, and desktop audio
/// is never distorted or voice-gated.
pub fn build_screenshare_audio_source_options() -> AudioSourceOptions {
    AudioSourceOptions {
        echo_cancellation: false,
        noise_suppression: false,
        auto_gain_control: false,
    }
}

/// Builds LiveKit [`TrackPublishOptions`] for the dedicated `TrackSource::ScreenshareAudio` track.
pub fn build_screenshare_audio_publish_options() -> TrackPublishOptions {
    TrackPublishOptions {
        source: TrackSource::ScreenshareAudio,
        dtx: false,
        red: true,
        audio_encoding: Some(AudioEncoding {
            max_bitrate: SCREENSHARE_AUDIO_BITRATE_BPS,
        }),
        ..Default::default()
    }
}

/// Generates strictly positive, monotonically increasing microsecond timestamps anchored to the
/// `NativeVideoSource` clock epoch when the screenshare pump starts (after `publish_track().await`).
#[derive(Debug, Clone)]
struct MonotonicFrameTimestamper {
    anchor_epoch_us: i64,
    anchor_instant: Instant,
    last_ts_us: Option<i64>,
}

impl MonotonicFrameTimestamper {
    fn new() -> Self {
        let now_epoch_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .and_then(|d| i64::try_from(d.as_micros()).ok())
            .unwrap_or(1)
            .max(1);
        Self::with_anchor(now_epoch_us, Instant::now())
    }

    fn with_anchor(anchor_epoch_us: i64, anchor_instant: Instant) -> Self {
        Self {
            anchor_epoch_us: anchor_epoch_us.max(1),
            anchor_instant,
            last_ts_us: None,
        }
    }

    fn next_timestamp_us(&mut self, now: Instant) -> i64 {
        let elapsed_us = i64::try_from(
            now.saturating_duration_since(self.anchor_instant)
                .as_micros(),
        )
        .unwrap_or(i64::MAX);
        let mut candidate = self.anchor_epoch_us.saturating_add(elapsed_us).max(1);
        if let Some(prev) = self.last_ts_us {
            let min_next = prev.saturating_add(MIN_FRAME_TIMESTAMP_STEP_US);
            if candidate < min_next {
                candidate = min_next;
            }
        }
        self.last_ts_us = Some(candidate);
        candidate
    }
}

/// Fixed-interval deadline pacer for `screen_video_pump`.
///
/// Advances `next_deadline += min_interval` instead of stamping `Instant::now()` after CPU
/// I420 conversion so conversion latency never drags 30/60 FPS down to 28 FPS, while clamping
/// after static-screen stalls so resuming capture never emits a catch-up frame burst.
#[derive(Debug, Clone)]
struct FrameDeadlinePacer {
    min_interval: Duration,
    next_deadline: Option<tokio::time::Instant>,
}

impl FrameDeadlinePacer {
    fn new(fps: u32) -> Self {
        let min_interval = Duration::from_nanos(1_000_000_000 / u64::from(fps.max(1)));
        Self {
            min_interval,
            next_deadline: None,
        }
    }

    #[inline]
    fn sleep_until_target(&self, now: tokio::time::Instant) -> Option<tokio::time::Instant> {
        self.next_deadline.filter(|&deadline| deadline > now)
    }

    #[inline]
    fn advance_after_send(&mut self, now: tokio::time::Instant) {
        let next = match self.next_deadline {
            None => now + self.min_interval,
            Some(deadline) if now > deadline + self.min_interval => now + self.min_interval,
            Some(deadline) => deadline + self.min_interval,
        };
        self.next_deadline = Some(next);
    }
}

type RemoteStreamTaskMap = Arc<StdMutex<HashMap<(String, String), JoinHandle<()>>>>;

/// Computes speaking-state transitions between `previous` and `current` remote speaker sets,
/// emitting `(participant_id, false)` for participants that stopped speaking and `(participant_id, true)`
/// for participants that started speaking.
fn diff_active_speakers(
    previous: &mut BTreeSet<String>,
    current: BTreeSet<String>,
) -> Vec<(String, bool)> {
    let mut transitions = Vec::new();
    for pid in previous.iter() {
        if !current.contains(pid) {
            transitions.push((pid.clone(), false));
        }
    }
    for pid in &current {
        if !previous.contains(pid) {
            transitions.push((pid.clone(), true));
        }
    }
    *previous = current;
    transitions
}

/// Production [`RtcTransport`] backed by `livekit` (`0.13`, Apache-2.0).
#[derive(Debug, Default, Clone, Copy)]
pub struct LiveKitTransport;

impl RtcTransport for LiveKitTransport {
    async fn connect(
        &self,
        mut req: ConnectRequest,
    ) -> Result<
        (
            Box<dyn RtcTransportSession>,
            flume::Receiver<TransportEvent>,
        ),
        RtcError,
    > {
        ensure_rustls_crypto_provider();

        let local_key_index = req.local_key_index;
        let local_key = Zeroizing::new(std::mem::take(&mut req.local_key));
        let key_provider = KeyProvider::new(KeyProviderOptions {
            ratchet_window_size: 16,
            key_ring_size: i32::from(LIVEKIT_KEY_RING_SIZE),
            ..Default::default()
        });
        let local_identity = ParticipantIdentity(req.local_sfu_identity.clone());
        if !key_provider.set_key(
            &local_identity,
            i32::from(local_key_index),
            (*local_key).clone(),
        ) {
            return Err(RtcError::E2ee(format!(
                "KeyProvider rejected initial local key index {local_key_index} for `{}`",
                req.local_sfu_identity
            )));
        }

        let mut options = RoomOptions::default();
        options.auto_subscribe = true;
        options.adaptive_stream = true;
        options.dynacast = true;
        options.encryption = Some(E2eeOptions {
            encryption_type: EncryptionType::Gcm,
            key_provider: key_provider.clone(),
        });

        let (room, mut lk_events) = Room::connect(&req.sfu_url, &req.jwt, options)
            .await
            .map_err(|e| RtcError::Transport(format!("LiveKit connect failed: {e}")))?;
        let req_local_identity = req.local_sfu_identity.clone();
        drop(req);

        if !room.e2ee_manager().is_dc_encryption_enabled() {
            let _ = room.close().await;
            return Err(RtcError::E2ee(
                "LiveKit room-level data-channel encryption failed to initialize".to_owned(),
            ));
        }

        let actual_identity = room.local_participant().identity().to_string();
        if actual_identity != req_local_identity {
            // Re-install our local E2EE key under the server-confirmed participant identity too.
            if !key_provider.set_key(
                &ParticipantIdentity(actual_identity.clone()),
                i32::from(local_key_index),
                (*local_key).clone(),
            ) {
                let _ = room.close().await;
                return Err(RtcError::E2ee(format!(
                    "KeyProvider rejected local key index {local_key_index} for confirmed identity `{actual_identity}`"
                )));
            }
        }
        let e2ee_key_lock = TokioMutex::new((i32::from(local_key_index), local_key));
        tracing::info!(
            participant_id = %actual_identity,
            "LiveKit room connected"
        );

        let (evt_tx, evt_rx) = flume::bounded::<TransportEvent>(256);
        let remote_stream_tasks: RemoteStreamTaskMap = Arc::new(StdMutex::new(HashMap::new()));

        // Emit participants that were already connected before we joined.
        for (pid, participant) in room.remote_participants() {
            let _ = evt_tx.try_send(TransportEvent::ParticipantConnected {
                participant_id: pid.to_string(),
                display_name: non_empty(participant.name()),
            });
            for (sid, pub_entry) in participant.track_publications() {
                if let Some(track) = pub_entry.track() {
                    forward_subscribed_track(
                        pid.to_string(),
                        sid.to_string(),
                        pub_entry.source(),
                        track,
                        &evt_tx,
                        &remote_stream_tasks,
                    );
                }
            }
        }

        let remote_stream_tasks_ev = Arc::clone(&remote_stream_tasks);
        let event_task = tokio::spawn(async move {
            let mut sent_disconnected = false;
            let mut active_speakers = BTreeSet::<String>::new();
            while let Some(ev) = lk_events.recv().await {
                match ev {
                    RoomEvent::ParticipantConnected(p) => {
                        let _ = evt_tx
                            .send_async(TransportEvent::ParticipantConnected {
                                participant_id: p.identity().to_string(),
                                display_name: non_empty(p.name()),
                            })
                            .await;
                    }
                    RoomEvent::ParticipantDisconnected(p) => {
                        let pid = p.identity().to_string();
                        active_speakers.remove(&pid);
                        abort_participant_remote_streams(&remote_stream_tasks_ev, &pid);
                        let _ = evt_tx
                            .send_async(TransportEvent::ParticipantDisconnected {
                                participant_id: pid,
                            })
                            .await;
                    }
                    RoomEvent::TrackSubscribed {
                        track,
                        publication,
                        participant,
                    } => {
                        forward_subscribed_track(
                            participant.identity().to_string(),
                            publication.sid().to_string(),
                            publication.source(),
                            track,
                            &evt_tx,
                            &remote_stream_tasks_ev,
                        );
                    }
                    RoomEvent::TrackUnsubscribed {
                        track,
                        publication,
                        participant,
                    } => {
                        let pid = participant.identity().to_string();
                        let tid = publication.sid().to_string();
                        abort_remote_stream_task(&remote_stream_tasks_ev, &pid, &tid);
                        match track {
                            RemoteTrack::Audio(_) => {
                                let role = map_audio_role(publication.source());
                                let _ = evt_tx
                                    .send_async(TransportEvent::RemoteAudioTrackUnsubscribed {
                                        participant_id: pid,
                                        track_id: tid,
                                        role,
                                    })
                                    .await;
                            }
                            RemoteTrack::Video(_) => {
                                let _ = evt_tx
                                    .send_async(TransportEvent::RemoteVideoTrackUnsubscribed {
                                        participant_id: pid,
                                        track_id: tid,
                                    })
                                    .await;
                            }
                        }
                    }
                    RoomEvent::TrackMuted {
                        participant: Participant::Remote(remote),
                        publication,
                    } => {
                        let _ = evt_tx
                            .send_async(TransportEvent::TrackMuteChanged {
                                participant_id: remote.identity().to_string(),
                                role: map_audio_role(publication.source()),
                                muted: true,
                            })
                            .await;
                    }
                    RoomEvent::TrackUnmuted {
                        participant: Participant::Remote(remote),
                        publication,
                    } => {
                        let _ = evt_tx
                            .send_async(TransportEvent::TrackMuteChanged {
                                participant_id: remote.identity().to_string(),
                                role: map_audio_role(publication.source()),
                                muted: false,
                            })
                            .await;
                    }
                    RoomEvent::ActiveSpeakersChanged { speakers } => {
                        let current: BTreeSet<String> = speakers
                            .into_iter()
                            .filter_map(|speaker| match speaker {
                                Participant::Remote(remote) => Some(remote.identity().to_string()),
                                Participant::Local(_) => None,
                            })
                            .collect();
                        for (participant_id, speaking) in
                            diff_active_speakers(&mut active_speakers, current)
                        {
                            let _ = evt_tx
                                .send_async(TransportEvent::ParticipantSpeakingChanged {
                                    participant_id,
                                    speaking,
                                })
                                .await;
                        }
                    }
                    RoomEvent::E2eeStateChanged { participant, state } => {
                        let pid = participant.identity().to_string();
                        let state_label = format!("{state:?}");
                        let encrypted_ok = state_label == "Ok" || state_label == "KeyRatcheted";
                        let _ = evt_tx
                            .send_async(TransportEvent::E2eeTrackStateChanged {
                                participant_id: pid,
                                track_id: String::new(),
                                encrypted_ok,
                                state_label,
                            })
                            .await;
                    }
                    RoomEvent::DataReceived {
                        payload,
                        topic,
                        kind,
                        participant,
                    } => {
                        let reliable = kind == DataPacketKind::Reliable;
                        let participant_id = participant.as_ref().map(|p| p.identity().to_string());
                        // Fail-closed: LiveKit synchronously updates `is_data_encrypted` before
                        // dispatching `DataReceived`, so any unencrypted packet makes `is_encrypted()`
                        // return `false`. Anonymous (`None`) packets are also rejected as unencrypted.
                        let was_encrypted = participant.as_ref().is_some_and(|p| p.is_encrypted());
                        let _ = evt_tx
                            .send_async(TransportEvent::DataPacketReceived {
                                participant_id,
                                topic,
                                payload: (*payload).clone(),
                                reliable,
                                was_encrypted,
                            })
                            .await;
                    }
                    RoomEvent::Reconnecting => {
                        let _ = evt_tx.send_async(TransportEvent::Reconnecting).await;
                    }
                    RoomEvent::Reconnected => {
                        let _ = evt_tx.send_async(TransportEvent::Reconnected).await;
                    }
                    RoomEvent::Disconnected { reason } => {
                        abort_all_remote_streams(&remote_stream_tasks_ev);
                        let _ = evt_tx
                            .send_async(TransportEvent::Disconnected {
                                reason: Some(format!("{reason:?}")),
                            })
                            .await;
                        sent_disconnected = true;
                        break;
                    }
                    _ => {}
                }
            }
            if !sent_disconnected {
                abort_all_remote_streams(&remote_stream_tasks_ev);
                let _ = evt_tx
                    .send_async(TransportEvent::Disconnected {
                        reason: Some("LiveKit event stream closed".to_owned()),
                    })
                    .await;
            }
        });

        let session = LiveKitSession {
            room: Arc::new(room),
            key_provider,
            local_identity: actual_identity,
            e2ee_key_lock,
            mic_track: None,
            mic_pub_sid: None,
            mic_pump: None,
            screen_video_track: None,
            screen_video_pub_sid: None,
            screen_video_pump: None,
            screen_audio_track: None,
            screen_audio_pub_sid: None,
            screen_audio_pump: None,
            remote_stream_tasks,
            event_task: Some(event_task),
        };

        Ok((Box::new(session), evt_rx))
    }
}

struct LiveKitSession {
    room: Arc<Room>,
    key_provider: KeyProvider,
    local_identity: String,
    /// Serializes `KeyProvider::set_key`, `reassert_local_key_index`, local `FrameCryptor`
    /// key-index updates, and `publish_data` so remote key installs never race data-channel
    /// encryption's read of `KeyProvider::latest_key_index`.
    e2ee_key_lock: TokioMutex<(i32, Zeroizing<Vec<u8>>)>,
    mic_track: Option<LocalAudioTrack>,
    mic_pub_sid: Option<TrackSid>,
    mic_pump: Option<JoinHandle<()>>,
    screen_video_track: Option<LocalVideoTrack>,
    screen_video_pub_sid: Option<TrackSid>,
    screen_video_pump: Option<JoinHandle<()>>,
    screen_audio_track: Option<LocalAudioTrack>,
    screen_audio_pub_sid: Option<TrackSid>,
    screen_audio_pump: Option<JoinHandle<()>>,
    remote_stream_tasks: RemoteStreamTaskMap,
    event_task: Option<JoinHandle<()>>,
}

impl Drop for LiveKitSession {
    fn drop(&mut self) {
        if let Some(t) = self.mic_pump.take() {
            t.abort();
        }
        if let Some(t) = self.screen_video_pump.take() {
            t.abort();
        }
        if let Some(t) = self.screen_audio_pump.take() {
            t.abort();
        }
        if let Some(t) = self.event_task.take() {
            t.abort();
        }
        if let Ok(mut guard) = self.remote_stream_tasks.lock() {
            for (_, task) in guard.drain() {
                task.abort();
            }
        }
    }
}

impl RtcTransportSession for LiveKitSession {
    fn local_identity(&self) -> &str {
        &self.local_identity
    }

    fn is_e2ee_enabled(&self) -> bool {
        self.room.e2ee_manager().enabled()
    }

    fn is_data_encryption_enabled(&self) -> bool {
        self.room.e2ee_manager().is_dc_encryption_enabled()
    }

    fn set_participant_key<'a>(
        &'a self,
        participant_identity: &'a str,
        key_index: u8,
        key: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
        Box::pin(async move {
            let mut guard = self.e2ee_key_lock.lock().await;
            let ok = self.key_provider.set_key(
                &ParticipantIdentity(participant_identity.to_owned()),
                i32::from(key_index),
                key.to_vec(),
            );
            if !ok {
                tracing::warn!(
                    participant_identity,
                    key_index,
                    "LiveKit KeyProvider rejected participant E2EE key"
                );
                return Err(RtcError::E2ee(format!(
                    "KeyProvider rejected key index {key_index} for `{participant_identity}`"
                )));
            }
            if participant_identity == self.local_identity {
                *guard = (i32::from(key_index), Zeroizing::new(key.to_vec()));
            } else {
                self.reassert_local_key_index_locked(guard.0, &guard.1)?;
            }
            Ok(())
        })
    }

    fn ratchet_local_key<'a>(
        &'a self,
        key_index: u8,
        new_key: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + 'a>> {
        Box::pin(async move {
            let mut guard = self.e2ee_key_lock.lock().await;
            let idx = i32::from(key_index);
            let ok = self.key_provider.set_key(
                &ParticipantIdentity(self.local_identity.clone()),
                idx,
                new_key.to_vec(),
            );
            if !ok {
                tracing::error!(
                    local_identity = %self.local_identity,
                    key_index,
                    "LiveKit KeyProvider rejected ratcheted local E2EE key"
                );
                return Err(RtcError::E2ee(format!(
                    "KeyProvider rejected ratcheted local key index {key_index}"
                )));
            }
            *guard = (idx, Zeroizing::new(new_key.to_vec()));
            let updated = self.sync_local_frame_cryptors_key_index(idx);
            tracing::debug!(
                key_index,
                local_frame_cryptors_updated = updated,
                "Propagated ratcheted E2EE key index across local RTP sender FrameCryptors"
            );
            Ok(())
        })
    }

    fn publish_microphone(
        &mut self,
        profile: VoiceProfile,
    ) -> Pin<Box<dyn Future<Output = Result<FrameSender<RawAudioFrame>, RtcError>> + Send + '_>>
    {
        Box::pin(async move {
            self.unpublish_microphone().await?;

            let params = profile.params();
            let audio_opts = AudioSourceOptions {
                echo_cancellation: params.echo_cancellation,
                noise_suppression: params.noise_suppression,
                auto_gain_control: params.auto_gain_control,
            };
            let source = NativeAudioSource::new(audio_opts, CANONICAL_AUDIO_SAMPLE_RATE_HZ, 1, 100);
            let track = LocalAudioTrack::create_audio_track(
                "ratrix-mic",
                RtcAudioSource::Native(source.clone()),
            );

            let pub_opts = TrackPublishOptions {
                source: TrackSource::Microphone,
                dtx: params.dtx,
                red: params.red,
                audio_encoding: Some(AudioEncoding {
                    max_bitrate: params.opus_bitrate_bps,
                }),
                ..Default::default()
            };

            let pub_handle = self
                .room
                .local_participant()
                .publish_track(LocalTrack::Audio(track.clone()), pub_opts)
                .await
                .map_err(|e| RtcError::Transport(format!("publish_microphone failed: {e}")))?;
            {
                let guard = self.e2ee_key_lock.lock().await;
                self.sync_local_frame_cryptors_key_index(guard.0);
            }

            let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
            let pump = spawn_audio_frame_pump(rx, source, 1);

            self.mic_track = Some(track);
            self.mic_pub_sid = Some(pub_handle.sid());
            self.mic_pump = Some(pump);
            Ok(tx)
        })
    }

    fn set_microphone_muted(
        &mut self,
        muted: bool,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            if let Some(track) = &self.mic_track {
                if muted {
                    track.mute();
                } else {
                    track.unmute();
                }
            }
            Ok(())
        })
    }

    fn unpublish_microphone(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            if let Some(track) = &self.mic_track {
                track.mute();
            }
            if let Some(pump) = self.mic_pump.take() {
                pump.abort();
                let _ = tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, pump).await;
            }
            self.mic_track = None;
            if let Some(sid) = self.mic_pub_sid.take() {
                match tokio::time::timeout(
                    LIVEKIT_TEARDOWN_TIMEOUT,
                    self.room.local_participant().unpublish_track(&sid),
                )
                .await
                {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "unpublish_microphone failed during teardown");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for LiveKit unpublish_microphone");
                    }
                }
            }
            Ok(())
        })
    }

    fn publish_screenshare_video(
        &mut self,
        spec: ScreenshareVideoPublishSpec,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            self.unpublish_screenshare_video().await?;

            let cfg = &spec.plan.config;
            let (init_w, init_h) = cfg.resolution.max_bounds().unwrap_or((1920, 1080));
            let source = NativeVideoSource::new(
                WebRtcVideoResolution {
                    width: init_w,
                    height: init_h,
                },
                true,
            );

            let track = LocalVideoTrack::create_video_track(
                "ratrix-screen",
                RtcVideoSource::Native(source.clone()),
            );

            let pub_opts = build_screenshare_video_publish_options(&spec.plan);

            tracing::info!(
                codec = cfg.codec.label(),
                fps = cfg.fps.as_u32(),
                bitrate_bps = cfg.max_bitrate_bps,
                backend = ?spec.plan.selected_encoder.backend,
                simulcast = pub_opts.simulcast,
                "Publishing LiveKit screenshare video track"
            );

            let pub_handle = self
                .room
                .local_participant()
                .publish_track(LocalTrack::Video(track.clone()), pub_opts)
                .await
                .map_err(|e| {
                    RtcError::Transport(format!("publish_screenshare_video failed: {e}"))
                })?;
            {
                let guard = self.e2ee_key_lock.lock().await;
                self.sync_local_frame_cryptors_key_index(guard.0);
            }

            let resolution = cfg.resolution;
            let fps = cfg.fps.as_u32();
            let frames = spec.frames;

            let pump = tokio::spawn(async move {
                let mut pacer = FrameDeadlinePacer::new(fps);
                let mut timestamper = MonotonicFrameTimestamper::new();

                while let Some(raw) = frames.recv().await {
                    if let Some(target) = pacer.sleep_until_target(tokio::time::Instant::now()) {
                        tokio::time::sleep_until(target).await;
                    }
                    // Coalesce to newest queued frame after pacing without dropping the resting frame.
                    let latest = match frames.recv_latest() {
                        Ok(newer) => newer,
                        Err(_) => raw,
                    };
                    let ts = timestamper.next_timestamp_us(Instant::now());
                    let i420_opt = convert_raw_frame_to_i420(&latest, resolution);
                    drop(latest);
                    if let Some(i420) = i420_opt {
                        let vf = VideoFrame {
                            rotation: VideoRotation::VideoRotation0,
                            timestamp_us: ts,
                            frame_metadata: None,
                            buffer: i420,
                        };
                        let _ = source.capture_frame(&vf);
                        drop(vf);
                        pacer.advance_after_send(tokio::time::Instant::now());
                    }
                }
            });

            self.screen_video_track = Some(track);
            self.screen_video_pub_sid = Some(pub_handle.sid());
            self.screen_video_pump = Some(pump);
            Ok(())
        })
    }

    fn unpublish_screenshare_video(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            let had_track = self.screen_video_track.is_some();
            let had_sid = self.screen_video_pub_sid.is_some();
            if had_track || had_sid || self.screen_video_pump.is_some() {
                tracing::info!(
                    "LiveKit unpublish_screenshare_video started (had_track={}, had_sid={})",
                    had_track,
                    had_sid
                );
            }
            if let Some(pump) = self.screen_video_pump.take() {
                pump.abort();
                let _ = tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, pump).await;
                tracing::info!("LiveKit screenshare video pump aborted");
            }
            if let Some(track) = self.screen_video_track.take() {
                track.disable();
                drop(track);
                tracing::info!("LiveKit local screenshare video track disabled and dropped");
            }
            if let Some(sid) = self.screen_video_pub_sid.take() {
                match tokio::time::timeout(
                    LIVEKIT_TEARDOWN_TIMEOUT,
                    self.room.local_participant().unpublish_track(&sid),
                )
                .await
                {
                    Ok(Ok(pub_handle)) => {
                        drop(pub_handle);
                        tracing::info!(
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "LiveKit unpublish_screenshare_video completed"
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "unpublish_screenshare_video failed during teardown");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for LiveKit unpublish_screenshare_video");
                    }
                }
            }
            Ok(())
        })
    }

    fn publish_screenshare_audio(
        &mut self,
        spec: ScreenshareAudioPublishSpec,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            self.unpublish_screenshare_audio().await?;

            let source = NativeAudioSource::new(
                build_screenshare_audio_source_options(),
                CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                2,
                120,
            );
            let track = LocalAudioTrack::create_audio_track(
                "ratrix-screen-audio",
                RtcAudioSource::Native(source.clone()),
            );

            let pub_opts = build_screenshare_audio_publish_options();

            let pub_handle = self
                .room
                .local_participant()
                .publish_track(LocalTrack::Audio(track.clone()), pub_opts)
                .await
                .map_err(|e| {
                    RtcError::Transport(format!("publish_screenshare_audio failed: {e}"))
                })?;
            {
                let guard = self.e2ee_key_lock.lock().await;
                self.sync_local_frame_cryptors_key_index(guard.0);
            }

            let pump = spawn_audio_frame_pump(spec.frames, source, 2);
            self.screen_audio_track = Some(track);
            self.screen_audio_pub_sid = Some(pub_handle.sid());
            self.screen_audio_pump = Some(pump);
            Ok(())
        })
    }

    fn unpublish_screenshare_audio(
        &mut self,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            let started = Instant::now();
            let had_track = self.screen_audio_track.is_some();
            let had_sid = self.screen_audio_pub_sid.is_some();
            if had_track || had_sid || self.screen_audio_pump.is_some() {
                tracing::info!(
                    "LiveKit unpublish_screenshare_audio started (had_track={}, had_sid={})",
                    had_track,
                    had_sid
                );
            }
            if let Some(pump) = self.screen_audio_pump.take() {
                pump.abort();
                let _ = tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, pump).await;
                tracing::info!("LiveKit screenshare audio pump aborted");
            }
            if let Some(track) = self.screen_audio_track.take() {
                track.disable();
                drop(track);
                tracing::info!("LiveKit local screenshare audio track disabled and dropped");
            }
            if let Some(sid) = self.screen_audio_pub_sid.take() {
                match tokio::time::timeout(
                    LIVEKIT_TEARDOWN_TIMEOUT,
                    self.room.local_participant().unpublish_track(&sid),
                )
                .await
                {
                    Ok(Ok(pub_handle)) => {
                        drop(pub_handle);
                        tracing::info!(
                            elapsed_ms = started.elapsed().as_millis() as u64,
                            "LiveKit unpublish_screenshare_audio completed"
                        );
                    }
                    Ok(Err(err)) => {
                        tracing::warn!(%err, "unpublish_screenshare_audio failed during teardown");
                    }
                    Err(_) => {
                        tracing::warn!("Timed out waiting for LiveKit unpublish_screenshare_audio");
                    }
                }
            }
            Ok(())
        })
    }

    fn collect_stats(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<RawTransportStats, RtcError>> + Send + '_>> {
        Box::pin(async move {
            let stats = self
                .room
                .get_stats()
                .await
                .map_err(|e| RtcError::Transport(format!("get_stats failed: {e}")))?;

            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);

            Ok(extract_raw_stats(
                now_ms,
                &stats.publisher_stats,
                &stats.subscriber_stats,
                self.screen_video_pub_sid.is_some(),
            ))
        })
    }

    fn send_encrypted_data(
        &self,
        topic: String,
        payload: Vec<u8>,
    ) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            if !self.is_data_encryption_enabled() {
                return Err(RtcError::E2ee(
                    "refusing to send data packet while LiveKit data encryption is disabled"
                        .to_owned(),
                ));
            }
            let guard = self.e2ee_key_lock.lock().await;
            self.reassert_local_key_index_locked(guard.0, &guard.1)?;
            let res = tokio::time::timeout(
                DATA_PUBLISH_TIMEOUT,
                self.room.local_participant().publish_data(DataPacket {
                    payload,
                    topic: Some(topic),
                    reliable: true,
                    destination_identities: Vec::new(),
                }),
            )
            .await;
            drop(guard);
            match res {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(RtcError::Transport(format!("publish_data failed: {e}"))),
                Err(_) => Err(RtcError::Transport("publish_data timed out".to_owned())),
            }
        })
    }

    fn disconnect(&mut self) -> Pin<Box<dyn Future<Output = Result<(), RtcError>> + Send + '_>> {
        Box::pin(async move {
            if let Some(t) = self.event_task.take() {
                t.abort();
                let _ = tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, t).await;
            }
            let drained: Vec<JoinHandle<()>> = {
                let mut guard = self
                    .remote_stream_tasks
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.drain().map(|(_, h)| h).collect()
            };
            for handle in drained {
                handle.abort();
                let _ = tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, handle).await;
            }
            let _ = self.unpublish_screenshare_audio().await;
            let _ = self.unpublish_screenshare_video().await;
            let _ = self.unpublish_microphone().await;
            match tokio::time::timeout(LIVEKIT_TEARDOWN_TIMEOUT, self.room.close()).await {
                Ok(res) => res.map_err(|e| RtcError::Transport(format!("room close failed: {e}"))),
                Err(_) => {
                    tracing::warn!("Timed out waiting for LiveKit room.close()");
                    Ok(())
                }
            }
        })
    }
}

fn apply_local_key_index_to_cryptors<T, I, F>(
    local_identity: &str,
    key_index: i32,
    entries: I,
    mut set_index: F,
) -> usize
where
    I: IntoIterator<Item = (String, T)>,
    F: FnMut(&T, i32),
{
    let mut updated = 0usize;
    for (participant_identity, cryptor) in entries {
        if participant_identity == local_identity {
            set_index(&cryptor, key_index);
            updated += 1;
        }
    }
    updated
}

impl LiveKitSession {
    fn reassert_local_key_index_locked(
        &self,
        local_idx: i32,
        local_key: &[u8],
    ) -> Result<(), RtcError> {
        if self.key_provider.get_latest_key_index() != local_idx {
            let ok = self.key_provider.set_key(
                &ParticipantIdentity(self.local_identity.clone()),
                local_idx,
                local_key.to_vec(),
            );
            if !ok {
                tracing::error!(
                    local_identity = %self.local_identity,
                    local_idx,
                    "Failed to reassert local E2EE key index on LiveKit KeyProvider"
                );
                return Err(RtcError::E2ee(format!(
                    "KeyProvider failed to reassert local key index {local_idx}"
                )));
            }
        }
        Ok(())
    }

    fn sync_local_frame_cryptors_key_index(&self, key_index: i32) -> usize {
        let cryptors = self.room.e2ee_manager().frame_cryptors();
        apply_local_key_index_to_cryptors(
            &self.local_identity,
            key_index,
            cryptors
                .into_iter()
                .map(|((pid, _sid), cryptor)| (pid.to_string(), cryptor)),
            |cryptor, idx| cryptor.set_key_index(idx),
        )
    }
}

fn spawn_audio_frame_pump(
    rx: FrameReceiver<RawAudioFrame>,
    source: NativeAudioSource,
    target_channels: usize,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut pending_i16 =
            Vec::<i16>::with_capacity(AUDIO_CHUNK_FRAMES_10MS * target_channels * 2);
        let mut scratch_i16 = Vec::<i16>::with_capacity(AUDIO_CHUNK_FRAMES_10MS * target_channels);
        let chunk_samples = AUDIO_CHUNK_FRAMES_10MS * target_channels;

        while let Some(frame) = rx.recv().await {
            let src_ch = frame.channels().count();
            let converted;
            let f32_slice = if src_ch == target_channels {
                frame.samples()
            } else {
                let dst_layout = if target_channels == 1 {
                    AudioChannels::Mono
                } else {
                    AudioChannels::Stereo
                };
                match ratrix_media::convert_interleaved_channels(
                    frame.samples(),
                    src_ch,
                    dst_layout,
                ) {
                    Ok(v) => {
                        converted = v;
                        converted.as_slice()
                    }
                    Err(_) => continue,
                }
            };

            f32_to_i16_into(f32_slice, &mut scratch_i16);
            pending_i16.extend_from_slice(&scratch_i16);

            while pending_i16.len() >= chunk_samples {
                let chunk: Vec<i16> = pending_i16.drain(..chunk_samples).collect();
                let audio_frame = AudioFrame {
                    data: chunk.into(),
                    sample_rate: CANONICAL_AUDIO_SAMPLE_RATE_HZ,
                    num_channels: target_channels as u32,
                    samples_per_channel: AUDIO_CHUNK_FRAMES_10MS as u32,
                };
                if source.capture_frame(&audio_frame).await.is_err() {
                    return;
                }
            }
        }
    })
}

fn abort_all_remote_streams(tasks: &RemoteStreamTaskMap) {
    let drained: Vec<JoinHandle<()>> = {
        let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
        guard.drain().map(|(_, h)| h).collect()
    };
    for handle in drained {
        handle.abort();
    }
}

fn abort_remote_stream_task(tasks: &RemoteStreamTaskMap, participant_id: &str, track_id: &str) {
    let key = (participant_id.to_owned(), track_id.to_owned());
    let removed = {
        let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&key)
    };
    if let Some(handle) = removed {
        handle.abort();
    }
}

fn abort_participant_remote_streams(tasks: &RemoteStreamTaskMap, participant_id: &str) {
    let removed: Vec<JoinHandle<()>> = {
        let mut guard = tasks.lock().unwrap_or_else(|e| e.into_inner());
        let keys: Vec<(String, String)> = guard
            .keys()
            .filter(|(pid, _)| pid == participant_id)
            .cloned()
            .collect();
        keys.into_iter().filter_map(|k| guard.remove(&k)).collect()
    };
    for handle in removed {
        handle.abort();
    }
}

fn forward_subscribed_track(
    participant_id: String,
    track_id: String,
    source: TrackSource,
    track: RemoteTrack,
    evt_tx: &flume::Sender<TransportEvent>,
    remote_stream_tasks: &RemoteStreamTaskMap,
) {
    abort_remote_stream_task(remote_stream_tasks, &participant_id, &track_id);
    let key = (participant_id.clone(), track_id.clone());

    match track {
        RemoteTrack::Audio(audio_track) => {
            let role = map_audio_role(source);
            let (tx, rx) = frame_channel::<RawAudioFrame>(DEFAULT_AUDIO_QUEUE_CAPACITY);
            let mut stream = NativeAudioStream::new(
                audio_track.rtc_track(),
                CANONICAL_AUDIO_SAMPLE_RATE_HZ as i32,
                2,
            );
            let handle = tokio::spawn(async move {
                let mut ts_us = 0u64;
                while let Some(frame) = stream.next().await {
                    let f32_samples = ratrix_media::pcm_i16_to_f32(&frame.data);
                    let stereo_samples = if frame.num_channels == 1 {
                        ratrix_media::mono_to_stereo(&f32_samples)
                    } else if frame.num_channels == 2 {
                        f32_samples
                    } else {
                        match ratrix_media::downmix_to_stereo(
                            &f32_samples,
                            frame.num_channels as usize,
                        ) {
                            Ok(s) => s,
                            Err(_) => continue,
                        }
                    };
                    if let Ok(raw) =
                        RawAudioFrame::new_48khz(AudioChannels::Stereo, stereo_samples, ts_us)
                    {
                        ts_us = ts_us.saturating_add(raw.duration_us());
                        if tx.send_drop_oldest(raw).is_err() {
                            break;
                        }
                    }
                }
            });
            remote_stream_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, handle);
            let _ = evt_tx.try_send(TransportEvent::RemoteAudioTrackSubscribed {
                participant_id,
                track_id,
                role,
                frames: rx,
            });
        }
        RemoteTrack::Video(video_track) => {
            let (tx, rx) = frame_channel::<RawVideoFrame>(DEFAULT_VIDEO_QUEUE_CAPACITY);
            let mut stream = NativeVideoStream::new(video_track.rtc_track());
            let handle = tokio::spawn(async move {
                while let Some(frame) = stream.next().await {
                    if let Some(raw) = convert_livekit_video_to_raw(&frame) {
                        if tx.send_drop_oldest(raw).is_err() {
                            break;
                        }
                    }
                }
            });
            remote_stream_tasks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(key, handle);
            let _ = evt_tx.try_send(TransportEvent::RemoteVideoTrackSubscribed {
                participant_id,
                track_id,
                frames: rx,
            });
        }
    }
}

fn convert_raw_frame_to_i420(
    raw: &RawVideoFrame,
    preset: crate::encoder::ResolutionPreset,
) -> Option<I420Buffer> {
    let src_w = raw.width();
    let src_h = raw.height();
    let (even_w, even_h) = ((src_w & !1).max(2), (src_h & !1).max(2));
    let mut i420 = I420Buffer::new(even_w, even_h);
    let (dst_sy, dst_su, dst_sv) = i420.strides();
    let (dst_y, dst_u, dst_v) = i420.data_mut();

    match raw.format() {
        PixelFormat::Bgra => {
            let src = raw.plane(0)?;
            let src_stride = raw.stride(0);
            yuv_helper::argb_to_i420(
                src,
                src_stride,
                dst_y,
                dst_sy,
                dst_u,
                dst_su,
                dst_v,
                dst_sv,
                even_w as i32,
                even_h as i32,
            );
        }
        PixelFormat::Nv12 => {
            let src_y = raw.plane(0)?;
            let src_uv = raw.plane(1)?;
            yuv_helper::nv12_to_i420(
                src_y,
                raw.stride(0),
                src_uv,
                raw.stride(1),
                dst_y,
                dst_sy,
                dst_u,
                dst_su,
                dst_v,
                dst_sv,
                even_w as i32,
                even_h as i32,
            );
        }
        PixelFormat::I420 => {
            let src_y = raw.plane(0)?;
            let src_u = raw.plane(1)?;
            let src_v = raw.plane(2)?;
            copy_plane(
                src_y,
                raw.stride(0) as usize,
                dst_y,
                dst_sy as usize,
                even_w as usize,
                even_h as usize,
            );
            let cw = (even_w as usize) / 2;
            let ch = (even_h as usize) / 2;
            copy_plane(
                src_u,
                raw.stride(1) as usize,
                dst_u,
                dst_su as usize,
                cw,
                ch,
            );
            copy_plane(
                src_v,
                raw.stride(2) as usize,
                dst_v,
                dst_sv as usize,
                cw,
                ch,
            );
        }
    }

    let (target_w, target_h) = preset.compute_output_dimensions(even_w, even_h);
    if target_w != even_w || target_h != even_h {
        Some(i420.scale(target_w as i32, target_h as i32))
    } else {
        Some(i420)
    }
}

fn copy_plane(
    src: &[u8],
    src_stride: usize,
    dst: &mut [u8],
    dst_stride: usize,
    row_bytes: usize,
    rows: usize,
) {
    for r in 0..rows {
        let s_off = r * src_stride;
        let d_off = r * dst_stride;
        if s_off + row_bytes <= src.len() && d_off + row_bytes <= dst.len() {
            dst[d_off..d_off + row_bytes].copy_from_slice(&src[s_off..s_off + row_bytes]);
        }
    }
}

fn convert_livekit_video_to_raw(frame: &VideoFrame<BoxVideoBuffer>) -> Option<RawVideoFrame> {
    let i420 = frame.buffer.to_i420();
    let w = i420.width();
    let h = i420.height();
    let (sy, su, sv) = i420.strides();
    let (y, u, v) = i420.data();
    let ts_us = u64::try_from(frame.timestamp_us).unwrap_or(0);
    RawVideoFrame::from_planes(PixelFormat::I420, w, h, &[(y, sy), (u, su), (v, sv)], ts_us).ok()
}

fn extract_raw_stats(
    timestamp_ms: u64,
    publisher_stats: &[RtcStats],
    subscriber_stats: &[RtcStats],
    local_video_active: bool,
) -> RawTransportStats {
    let mut out = RawTransportStats {
        timestamp_ms,
        ..Default::default()
    };
    let mut codecs_by_id = std::collections::HashMap::<&str, VideoCodec>::new();

    for stat in publisher_stats.iter().chain(subscriber_stats.iter()) {
        if let RtcStats::Codec(c) = stat {
            if let Some(vc) = parse_mime_video_codec(&c.codec.mime_type) {
                codecs_by_id.insert(c.rtc.id.as_str(), vc);
            }
        }
    }

    for stat in publisher_stats {
        match stat {
            RtcStats::OutboundRtp(o) => {
                if o.stream.kind == "video" {
                    if !local_video_active || !o.outbound.active {
                        continue;
                    }
                    out.video_bytes_total = out.video_bytes_total.saturating_add(o.sent.bytes_sent);
                    out.video_frames_total = out
                        .video_frames_total
                        .saturating_add(u64::from(o.outbound.frames_sent));
                    out.packets_received_or_sent_total = out
                        .packets_received_or_sent_total
                        .saturating_add(o.sent.packets_sent);
                    if o.outbound.frame_width > 0 && o.outbound.frame_height > 0 {
                        out.active_resolution =
                            Some((o.outbound.frame_width, o.outbound.frame_height));
                    }
                    if o.outbound.frames_per_second > 0.0 {
                        out.reported_fps = Some(o.outbound.frames_per_second as f32);
                    }
                    if !o.outbound.encoder_implementation.is_empty() {
                        out.encoder_implementation =
                            Some(o.outbound.encoder_implementation.clone());
                    }
                    if let Some(&vc) = codecs_by_id.get(o.stream.codec_id.as_str()) {
                        out.active_video_codec = Some(vc);
                    }
                } else if o.stream.kind == "audio" {
                    out.audio_bytes_total = out.audio_bytes_total.saturating_add(o.sent.bytes_sent);
                    out.packets_received_or_sent_total = out
                        .packets_received_or_sent_total
                        .saturating_add(o.sent.packets_sent);
                }
            }
            RtcStats::RemoteInboundRtp(ri) => {
                if ri.remote_inbound.round_trip_time > 0.0 && out.rtt_ms.is_none() {
                    out.rtt_ms = Some((ri.remote_inbound.round_trip_time * 1000.0).round() as u32);
                }
                if ri.received.packets_lost > 0 {
                    out.packets_lost_total = out
                        .packets_lost_total
                        .saturating_add(ri.received.packets_lost as u64);
                }
            }
            RtcStats::CandidatePair(cp)
                if cp.candidate_pair.nominated
                    && cp.candidate_pair.current_round_trip_time > 0.0 =>
            {
                out.rtt_ms =
                    Some((cp.candidate_pair.current_round_trip_time * 1000.0).round() as u32);
            }
            _ => {}
        }
    }

    for stat in subscriber_stats {
        match stat {
            RtcStats::InboundRtp(i) => {
                if i.stream.kind == "video" {
                    if out.video_bytes_total == 0 {
                        out.video_bytes_total = out
                            .video_bytes_total
                            .saturating_add(i.inbound.bytes_received);
                        out.video_frames_total = out
                            .video_frames_total
                            .saturating_add(u64::from(i.inbound.frames_decoded));
                    }
                    if out.active_resolution.is_none()
                        && i.inbound.frame_width > 0
                        && i.inbound.frame_height > 0
                    {
                        out.active_resolution =
                            Some((i.inbound.frame_width, i.inbound.frame_height));
                    }
                    if out.reported_fps.is_none() && i.inbound.frames_per_second > 0.0 {
                        out.reported_fps = Some(i.inbound.frames_per_second as f32);
                    }
                    if out.active_video_codec.is_none() {
                        if let Some(&vc) = codecs_by_id.get(i.stream.codec_id.as_str()) {
                            out.active_video_codec = Some(vc);
                        }
                    }
                } else if i.stream.kind == "audio" && out.audio_bytes_total == 0 {
                    out.audio_bytes_total = out
                        .audio_bytes_total
                        .saturating_add(i.inbound.bytes_received);
                }
                out.packets_received_or_sent_total = out
                    .packets_received_or_sent_total
                    .saturating_add(i.received.packets_received);
                if i.received.packets_lost > 0 {
                    out.packets_lost_total = out
                        .packets_lost_total
                        .saturating_add(i.received.packets_lost as u64);
                }
            }
            RtcStats::CandidatePair(cp)
                if out.rtt_ms.is_none()
                    && cp.candidate_pair.nominated
                    && cp.candidate_pair.current_round_trip_time > 0.0 =>
            {
                out.rtt_ms =
                    Some((cp.candidate_pair.current_round_trip_time * 1000.0).round() as u32);
            }
            _ => {}
        }
    }

    out
}

fn parse_mime_video_codec(mime: &str) -> Option<VideoCodec> {
    let lower = mime.to_ascii_lowercase();
    if lower.contains("h264") {
        Some(VideoCodec::H264)
    } else if lower.contains("vp8") {
        Some(VideoCodec::Vp8)
    } else if lower.contains("vp9") {
        Some(VideoCodec::Vp9)
    } else if lower.contains("av1") {
        Some(VideoCodec::Av1)
    } else {
        None
    }
}

fn map_video_codec(codec: VideoCodec) -> LkVideoCodec {
    match codec {
        VideoCodec::H264 => LkVideoCodec::H264,
        VideoCodec::Vp8 => LkVideoCodec::VP8,
        VideoCodec::Vp9 => LkVideoCodec::VP9,
        VideoCodec::Av1 => LkVideoCodec::AV1,
    }
}

fn map_encoder_backend(backend: EncoderBackend) -> VideoEncoderBackend {
    match backend {
        EncoderBackend::Nvenc => VideoEncoderBackend::Nvenc,
        EncoderBackend::Vaapi => VideoEncoderBackend::Vaapi,
        #[cfg(target_os = "windows")]
        EncoderBackend::MediaFoundation => VideoEncoderBackend::Hardware,
        #[cfg(not(target_os = "windows"))]
        EncoderBackend::MediaFoundation => VideoEncoderBackend::Auto,
        EncoderBackend::Software => VideoEncoderBackend::Software,
    }
}

fn map_audio_role(source: TrackSource) -> AudioTrackRole {
    match source {
        TrackSource::ScreenshareAudio => AudioTrackRole::ScreenShareAudio,
        _ => AudioTrackRole::Voice,
    }
}

fn non_empty(s: String) -> Option<String> {
    if s.trim().is_empty() {
        None
    } else {
        Some(s)
    }
}

#[cfg(test)]
mod tests {
    use livekit::webrtc::stats::{dictionaries, CodecStats, OutboundRtpStats};
    use ratrix_media::software_fallback_encoder;

    use super::*;
    use crate::encoder::{FrameRatePreset, ResolutionPreset, ScreenshareConfig};

    #[test]
    fn screenshare_publish_options_disables_simulcast() {
        let plan = ResolvedScreensharePlan {
            config: ScreenshareConfig {
                codec: VideoCodec::H264,
                resolution: ResolutionPreset::P1080,
                fps: FrameRatePreset::Fps60,
                max_bitrate_bps: 6_500_000,
                simulcast: true,
                preferred_backend: Some(EncoderBackend::Software),
                include_system_audio: true,
            },
            selected_encoder: software_fallback_encoder(),
            fallback_reason: None,
        };

        let opts = build_screenshare_video_publish_options(&plan);
        assert!(!opts.simulcast);
        assert_eq!(opts.source, TrackSource::Screenshare);
        assert_eq!(opts.video_codec, LkVideoCodec::H264);
        assert_eq!(opts.video_encoder, VideoEncoderBackend::Software);
        let enc = opts.video_encoding.expect("video encoding present");
        assert_eq!(enc.max_bitrate, 6_500_000);
        assert!((enc.max_framerate - 60.0).abs() < f64::EPSILON);
    }

    #[test]
    fn screenshare_audio_publish_options_disable_voice_dsp_and_dtx_with_screenshare_source() {
        let src_opts = build_screenshare_audio_source_options();
        assert!(!src_opts.echo_cancellation);
        assert!(!src_opts.noise_suppression);
        assert!(!src_opts.auto_gain_control);

        let pub_opts = build_screenshare_audio_publish_options();
        assert_eq!(pub_opts.source, TrackSource::ScreenshareAudio);
        assert!(!pub_opts.dtx);
        assert!(pub_opts.red);
        let enc = pub_opts
            .audio_encoding
            .expect("screenshare audio encoding present");
        assert_eq!(enc.max_bitrate, SCREENSHARE_AUDIO_BITRATE_BPS);

        assert_eq!(
            map_audio_role(TrackSource::ScreenshareAudio),
            AudioTrackRole::ScreenShareAudio
        );
        assert_eq!(
            map_audio_role(TrackSource::Microphone),
            AudioTrackRole::Voice
        );
    }

    #[test]
    fn monotonic_frame_timestamper_is_strictly_positive_and_monotonic() {
        let t0 = Instant::now();
        let mut ts = MonotonicFrameTimestamper::with_anchor(0, t0);
        let first = ts.next_timestamp_us(t0);
        assert!(first >= 1);

        // Same instant still advances by at least 1_000 us for libwebrtc TimestampAligner.
        let second = ts.next_timestamp_us(t0);
        assert!(second >= first + MIN_FRAME_TIMESTAMP_STEP_US);

        // Elapsed time advances past minimum step cleanly.
        let third = ts.next_timestamp_us(t0 + Duration::from_millis(33));
        assert!(third >= first + 33_000);
        assert!(third >= second + MIN_FRAME_TIMESTAMP_STEP_US);
    }

    #[test]
    fn extract_raw_stats_ignores_inactive_or_unpublished_outbound_video_and_never_fabricates_fps() {
        let codec_stat = RtcStats::Codec(CodecStats {
            rtc: dictionaries::RtcStats {
                id: "codec-h264".to_owned(),
                ..Default::default()
            },
            codec: dictionaries::CodecStats {
                mime_type: "video/H264".to_owned(),
                ..Default::default()
            },
        });
        let inactive_outbound = RtcStats::OutboundRtp(OutboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "video".to_owned(),
                codec_id: "codec-h264".to_owned(),
                ..Default::default()
            },
            outbound: dictionaries::OutboundRtpStreamStats {
                frame_width: 1920,
                frame_height: 1080,
                frames_per_second: 0.0,
                encoder_implementation: "OpenH264".to_owned(),
                active: false,
                ..Default::default()
            },
            ..Default::default()
        });

        let stats_inactive =
            extract_raw_stats(1_000, &[codec_stat.clone(), inactive_outbound], &[], true);
        assert_eq!(stats_inactive.active_video_codec, None);
        assert_eq!(stats_inactive.active_resolution, None);
        assert_eq!(stats_inactive.reported_fps, None);
        assert_eq!(stats_inactive.encoder_implementation, None);

        // Even if outbound.active is still true briefly while screen_video_pub_sid was cleared,
        // local_video_active == false suppresses stale historical outbound stats and never fakes 30fps.
        let stale_active_outbound = RtcStats::OutboundRtp(OutboundRtpStats {
            stream: dictionaries::RtpStreamStats {
                kind: "video".to_owned(),
                codec_id: "codec-h264".to_owned(),
                ..Default::default()
            },
            outbound: dictionaries::OutboundRtpStreamStats {
                frame_width: 1920,
                frame_height: 1080,
                frames_per_second: 0.0,
                encoder_implementation: "OpenH264".to_owned(),
                active: true,
                ..Default::default()
            },
            ..Default::default()
        });
        let stats_unpublished = extract_raw_stats(
            2_000,
            &[codec_stat.clone(), stale_active_outbound.clone()],
            &[],
            false,
        );
        assert_eq!(stats_unpublished.active_video_codec, None);
        assert_eq!(stats_unpublished.active_resolution, None);
        assert_eq!(stats_unpublished.reported_fps, None);

        // While published and active with frames_per_second == 0.0, reported_fps stays None (not faked 30.0).
        let stats_live_idle =
            extract_raw_stats(3_000, &[codec_stat, stale_active_outbound], &[], true);
        assert_eq!(stats_live_idle.active_video_codec, Some(VideoCodec::H264));
        assert_eq!(stats_live_idle.active_resolution, Some((1920, 1080)));
        assert_eq!(stats_live_idle.reported_fps, None);
    }

    #[test]
    fn frame_deadline_pacer_holds_true_30_and_60_fps_under_conversion_latency_and_clamps_stalls() {
        for fps in [30u32, 60u32] {
            let mut pacer = FrameDeadlinePacer::new(fps);
            let t0 = tokio::time::Instant::now();
            let conversion_latency = Duration::from_millis(3);
            let mut sim_now = t0;
            let mut send_times = Vec::with_capacity(60);

            for _ in 0..60 {
                if let Some(target) = pacer.sleep_until_target(sim_now) {
                    sim_now = target;
                }
                sim_now += conversion_latency;
                send_times.push(sim_now);
                pacer.advance_after_send(sim_now);
            }

            let steady_elapsed = send_times.last().unwrap().duration_since(send_times[1]);
            let expected = pacer.min_interval * 58;
            // Conversion latency only offsets the initial frame; steady-state pacing has zero drift.
            assert_eq!(steady_elapsed, expected, "zero drift expected at {fps} fps");

            // Simulate a 3-second static screen idle pause: deadline must clamp to now + min_interval.
            let after_idle = sim_now + Duration::from_secs(3);
            assert!(pacer.sleep_until_target(after_idle).is_none());
            pacer.advance_after_send(after_idle + conversion_latency);
            let next_target = pacer
                .sleep_until_target(after_idle + conversion_latency)
                .expect("stall clamp must schedule next frame one interval ahead");
            assert_eq!(
                next_target,
                after_idle + conversion_latency + pacer.min_interval
            );
        }
    }

    #[test]
    fn key_provider_ring_aligns_with_255_slots_and_ratchet_wraparound_past_index_16() {
        use crate::signalling::ParticipantKeyRing;
        use livekit::e2ee::key_provider::MAX_KEY_RING_SIZE;

        assert_eq!(i32::from(LIVEKIT_KEY_RING_SIZE), MAX_KEY_RING_SIZE);
        let kp = KeyProvider::new(KeyProviderOptions {
            ratchet_window_size: 16,
            key_ring_size: i32::from(LIVEKIT_KEY_RING_SIZE),
            ..Default::default()
        });
        assert_eq!(kp.key_ring_size(), 255);

        let local_id = ParticipantIdentity("@alice:matrix.org:ADEV".to_owned());
        let mut ring = ParticipantKeyRing::with_seed(
            "@alice:matrix.org".to_owned(),
            "ADEV".to_owned(),
            [0x11; 32],
        );
        assert!(kp.set_key(
            &local_id,
            i32::from(ring.local_key_index()),
            ring.local_key_bytes().to_vec(),
        ));

        // Rotate 24 times (well past index 15/16) — every rotation must install cleanly.
        for _ in 0..24 {
            let idx = ring.ratchet_local_key().expect("ratchet");
            assert!(
                kp.set_key(&local_id, i32::from(idx), ring.local_key_bytes().to_vec()),
                "KeyProvider must accept wrapped local key index {idx}"
            );
            assert_eq!(kp.get_latest_key_index(), i32::from(idx));
        }

        // Remote peers using key indices up to 254 are accepted; 255 is rejected.
        let bob_id = ParticipantIdentity("@bob:matrix.org:BDEV".to_owned());
        assert!(kp.set_key(&bob_id, 16, vec![0x22; 32]));
        assert!(kp.set_key(&bob_id, 254, vec![0x33; 32]));
        assert!(!kp.set_key(&bob_id, 255, vec![0x44; 32]));
    }

    #[test]
    fn apply_local_key_index_updates_all_local_senders_and_skips_remotes() {
        use std::cell::Cell;
        let mic = Cell::new(0);
        let screen_v = Cell::new(0);
        let screen_a = Cell::new(0);
        let remote = Cell::new(0);
        let count = apply_local_key_index_to_cryptors(
            "@alice:matrix.org:ADEV",
            5,
            vec![
                ("@alice:matrix.org:ADEV".to_owned(), &mic),
                ("@alice:matrix.org:ADEV".to_owned(), &screen_v),
                ("@alice:matrix.org:ADEV".to_owned(), &screen_a),
                ("@bob:matrix.org:BDEV".to_owned(), &remote),
            ],
            |cell, idx| cell.set(idx),
        );
        assert_eq!(count, 3);
        assert_eq!(mic.get(), 5);
        assert_eq!(screen_v.get(), 5);
        assert_eq!(screen_a.get(), 5);
        assert_eq!(remote.get(), 0);
    }

    #[tokio::test]
    async fn e2ee_key_lock_serializes_remote_set_key_against_async_data_publish() {
        let kp = Arc::new(KeyProvider::new(KeyProviderOptions {
            ratchet_window_size: 16,
            key_ring_size: i32::from(LIVEKIT_KEY_RING_SIZE),
            ..Default::default()
        }));
        let local_id = ParticipantIdentity("@alice:matrix.org:ADEV".to_owned());
        let remote_id = ParticipantIdentity("@bob:matrix.org:BDEV".to_owned());
        assert!(kp.set_key(&local_id, 3, vec![0x11; 32]));

        let key_lock = Arc::new(TokioMutex::new((3i32, vec![0x11u8; 32])));

        // Task A simulates send_encrypted_data: locks, reasserts 3, yields across an await,
        // and verifies latest_key_index stayed 3 across the entire critical section!
        let lock_a = Arc::clone(&key_lock);
        let kp_a = Arc::clone(&kp);
        let local_a = local_id.clone();
        let task_a = tokio::spawn(async move {
            for _ in 0..20 {
                let guard = lock_a.lock().await;
                if kp_a.get_latest_key_index() != guard.0 {
                    assert!(kp_a.set_key(&local_a, guard.0, guard.1.clone()));
                }
                tokio::task::yield_now().await;
                assert_eq!(kp_a.get_latest_key_index(), 3);
            }
        });

        // Task B simulates concurrent remote set_participant_key(idx=9) + reassert_local_key_index.
        let lock_b = Arc::clone(&key_lock);
        let kp_b = Arc::clone(&kp);
        let local_b = local_id;
        let task_b = tokio::spawn(async move {
            for _ in 0..20 {
                let guard = lock_b.lock().await;
                assert!(kp_b.set_key(&remote_id, 9, vec![0x22; 32]));
                if kp_b.get_latest_key_index() != guard.0 {
                    assert!(kp_b.set_key(&local_b, guard.0, guard.1.clone()));
                }
            }
        });

        let (ra, rb) = tokio::join!(task_a, task_b);
        ra.expect("task A");
        rb.expect("task B");
    }

    #[test]
    fn active_speakers_diff_clears_stopped_speakers() {
        let mut active = BTreeSet::new();

        let step1 = diff_active_speakers(&mut active, BTreeSet::from(["peer-a".to_owned()]));
        assert_eq!(step1, vec![("peer-a".to_owned(), true)]);

        let step2 = diff_active_speakers(&mut active, BTreeSet::from(["peer-b".to_owned()]));
        assert_eq!(
            step2,
            vec![("peer-a".to_owned(), false), ("peer-b".to_owned(), true),]
        );

        let step3 = diff_active_speakers(&mut active, BTreeSet::new());
        assert_eq!(step3, vec![("peer-b".to_owned(), false)]);
    }
}
