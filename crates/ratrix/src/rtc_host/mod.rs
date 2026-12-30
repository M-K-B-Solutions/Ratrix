//! Thin composition adapter bridging `ratrix-ui` (`RtcViewBridge`) with `ratrix-rtc` (`run_rtc_actor`)
//! and `ratrix-media` (`PlatformScreenCapture`, `PlatformAppAudioCapture`, `PlatformGlobalPtt`).

mod audio_and_ptt;
mod bridge_convert;
mod capture_host;
mod soundboard;
mod video_preview;

#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, HashMap, VecDeque},
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ratrix_core::{
    LocalCallModerationUpdate, MatrixBackend, MatrixSdkBackend, RoomDraft, SplitMediaCache,
};
use ratrix_media::{
    decode_soundboard_audio, sanitize_cue_sounds_volume, start_platform_audio_device_watcher,
    AudioDeviceDirection, AudioDeviceWatcherHandle, CallCue, CallCuePlaybackDecision,
    CallCueSettings, CallCueTracker, DecodedSoundClip, GlobalHotkeyEvent, GlobalHotkeySpec,
    GlobalHotkeysSession, GlobalPttSession, HardwareCapabilities, PttEvent, StaticHardwareProbe,
    SyntheticCaptureConfig, DEFAULT_SOUNDBOARD_MASTER_VOLUME,
};
use ratrix_rtc::{
    create_rtc_bridge, probe_livekit_runtime_encoders, run_rtc_actor, sender_audio_key,
    validate_mic_input_gain, validate_soundboard_volume, AudioDeviceSelection, AudioTrackRole,
    CpalAudioDevice, LiveKitTransport, LocalAudioDevice, MatrixSdkSignalling, NoopPttBackend,
    ReqwestJwtExchanger, RtcActorOptions, RtcCommand, RtcError, RtcEvent, RtcRoomModerationEvent,
    RtcUiBridge, SoundboardPlaybackHandle, SoundboardReverseTap, VoiceGate, VoiceInputMode,
    DEFAULT_MIC_INPUT_GAIN,
};
use ratrix_ui::{
    create_rtc_view_bridge, create_ui_video_slot,
    rtc_bridge::{UiAudioStreamKind, UiCallCuePreview},
    GlobalHotkeyDeduplicator, GlobalHotkeysStatus, HotkeyTriggerSource, KeybindAction,
    RtcViewBridge, RtcViewCommand, RtcViewEvent, RtcViewWorkerEndpoints, UiCallConnectionState,
    UiMicMeter, UiPttConfig, UiRtcState, UiVideoFrameSender, UiVoiceInputMode,
};
use tokio::{
    sync::{mpsc, oneshot, Notify, Semaphore},
    task::JoinHandle,
};

use crate::prefs::{persist_os_gpu_preference_on_save, save_rtc_prefs, PersistedRtcPrefs};

use audio_and_ptt::{
    abort_all_video_forwarders, abort_local_preview_forwarder, build_desired_global_hotkey_specs,
    refresh_audio_devices, start_idle_mic_test, stop_host_global_hotkeys, stop_host_ptt,
    stop_idle_mic_test, stop_video_forwarder, sync_audio_selection_voice_profile,
    sync_host_global_hotkeys_session, sync_host_ptt_session, sync_ptt_config_from_global_status,
    unifies_ptt_in_global_hotkeys_session, AudioDeviceWatchState,
};
use capture_host::{
    apply_selection_from_config, clear_discovered_targets, clear_portal_restore_token,
    clear_synthetic_capture, ensure_runtime_encoders_reconciled, needs_lazy_target_discovery,
    refresh_audio_apps, refresh_targets, set_synthetic_capture,
    view_command_needs_runtime_encoders, CaptureSelectionState, LazyRuntimeEncoders,
    PlatformScreenshareProvider, RuntimeEncoderReconcileCtx,
};
use soundboard::{
    spawn_soundboard_open, DecodedClipLru, DecodedPlayJob, LazySoundboardSlot,
    DECODED_CLIP_LRU_MAX_BYTES, DECODED_CLIP_LRU_MAX_ENTRIES, SOUNDBOARD_FETCH_CONCURRENCY,
};
use video_preview::{convert_local_preview_frame_shared_with_pool, LocalPreviewBufferPool};

#[cfg(test)]
use audio_and_ptt::{
    default_device_name, sync_host_global_hotkeys_session_with, sync_host_ptt_session_with,
    HostGlobalHotkeysBackend, HostGlobalHotkeysSessionHandle, HostGlobalHotkeysStart,
    HostPttBackend, HostPttSessionHandle,
};
#[cfg(test)]
use capture_host::{reconcile_caps_and_prefs, RuntimeEncoderProbeFn};
#[cfg(test)]
use soundboard::SoundboardOutputBackend;
#[cfg(test)]
use video_preview::{convert_local_preview_frame_with_pool, LOCAL_PREVIEW_POOL_MAX_BUFFERS};

pub use bridge_convert::{
    from_call_telemetry, from_graphics_prefs, from_hardware_caps, from_screenshare_audio_filter,
    from_voice_input_mode, from_voice_profile, to_encoder_backend, to_screenshare_audio_filter,
    to_screenshare_config, to_voice_input_mode, to_voice_profile,
};
#[allow(unused_imports)]
pub use bridge_convert::{
    from_encoder_backend, from_participant_state, from_video_codec, to_video_codec,
};
use bridge_convert::{from_global_hotkey_backend_status, merge_core_rtc_state};
pub use video_preview::convert_raw_video_frame;
#[allow(unused_imports)]
pub use video_preview::{compute_preview_dimensions, convert_local_preview_frame};

const VOLUME_PREFS_DEBOUNCE_MS: u64 = 250;

#[inline]
pub(super) fn lock_unpoisoned<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// Hydrates `(local_power_level, events_default, call_member_level)` for `room_id` from
/// `cached_room_power_levels`, falling back to `matrix_backend.local_room_call_power_levels`
/// so cold-join / restart calls ALWAYS enforce server-mute before outbound mic publishing.
async fn hydrate_room_power_levels_for_join(
    matrix_backend: &MatrixSdkBackend,
    cached_room_power_levels: &mut HashMap<String, (i64, i64, i64)>,
    room_id: &str,
) -> Option<(i64, i64, i64)> {
    if let Some(&pl) = cached_room_power_levels.get(room_id) {
        return Some(pl);
    }
    let pl = matrix_backend.local_room_call_power_levels(room_id).await?;
    cached_room_power_levels.insert(room_id.to_owned(), pl);
    Some(pl)
}

/// Cleans up Wayland portal restore tokens and capture target state on call teardown or
/// screenshare end so `ForceDisconnectCall` never leaks a stale portal restore token (S6).
fn cleanup_capture_selection_on_state_transition(
    was_active: bool,
    is_active: bool,
    active_screenshare_is_none: bool,
    selection: &StdMutex<CaptureSelectionState>,
) {
    if was_active && !is_active {
        clear_portal_restore_token(selection);
        clear_synthetic_capture(selection);
        clear_discovered_targets(selection);
    } else if active_screenshare_is_none {
        clear_portal_restore_token(selection);
    }
}

/// Drains any pending room-draft, tray-close, or user-status fallback watch updates into `prefs`,
/// returning whether `prefs` changed and needs persistence.
fn drain_watched_prefs(
    draft_watch_rx: &mut tokio::sync::watch::Receiver<BTreeMap<String, RoomDraft>>,
    tray_watch_rx: &mut tokio::sync::watch::Receiver<bool>,
    status_watch_rx: &mut tokio::sync::watch::Receiver<ratrix_core::SelectableUserStatus>,
    prefs: &mut PersistedRtcPrefs,
) -> bool {
    let mut changed = false;
    if let Ok(true) = draft_watch_rx.has_changed() {
        let latest = draft_watch_rx.borrow_and_update().clone();
        if prefs.replace_room_drafts(latest) {
            changed = true;
        }
    }
    if let Ok(true) = tray_watch_rx.has_changed() {
        let latest = *tray_watch_rx.borrow_and_update();
        if prefs.minimize_to_tray_on_close != latest {
            prefs.minimize_to_tray_on_close = latest;
            prefs.minimize_to_tray_default_on_migrated = true;
            changed = true;
        }
    }
    if let Ok(true) = status_watch_rx.has_changed() {
        let latest = *status_watch_rx.borrow_and_update();
        if prefs.last_user_status != latest {
            prefs.last_user_status = latest;
            changed = true;
        }
    }
    changed
}

/// Spawns `ratrix-rtc`'s `run_rtc_actor` plus the thin `RtcViewBridge` adapter on `bg_runtime`.
#[allow(clippy::too_many_arguments)]
pub fn start_rtc_host(
    bg_runtime: &tokio::runtime::Runtime,
    store_dir: PathBuf,
    hardware_caps: HardwareCapabilities,
    prefs: PersistedRtcPrefs,
    active_startup_gpu_id: Option<String>,
    matrix_backend: Arc<MatrixSdkBackend>,
    media_cache: Arc<SplitMediaCache>,
    draft_watch_rx: tokio::sync::watch::Receiver<BTreeMap<String, RoomDraft>>,
    tray_watch_rx: tokio::sync::watch::Receiver<bool>,
    status_watch_rx: tokio::sync::watch::Receiver<ratrix_core::SelectableUserStatus>,
    call_mod_rx: flume::Receiver<LocalCallModerationUpdate>,
    ringtone_settings_tx: tokio::sync::watch::Sender<(f32, bool)>,
) -> (RtcViewBridge, UiRtcState, JoinHandle<()>) {
    // P01 T1-1: the libwebrtc runtime encoder probe (CUDA/NVENC/VA-API) is deferred to the first
    // call/screenshare/encoder-settings use; startup only logs the OS hardware probe result.
    let runtime_encoders = LazyRuntimeEncoders::new(Arc::new(probe_livekit_runtime_encoders));

    let gpu_names: Vec<&str> = hardware_caps.gpus.iter().map(|g| g.name.as_str()).collect();
    let encoder_summary: Vec<String> = hardware_caps
        .available_encoders()
        .into_iter()
        .map(|e| format!("{:?}{:?}", e.backend, e.supported_codecs))
        .collect();
    tracing::info!(
        gpus = ?gpu_names,
        encoders = ?encoder_summary,
        "Initialized host hardware capabilities (libwebrtc runtime encoder probe deferred)"
    );

    let (view_bridge, view_endpoints) = create_rtc_view_bridge();

    let (last_vad_threshold_dbfs, last_vad_holdover_ms, last_vad_auto_sensitivity) =
        match prefs.voice_input_mode {
            VoiceInputMode::VoiceActivity {
                threshold_dbfs,
                holdover_ms,
                auto_sensitivity,
            } => (threshold_dbfs, holdover_ms, auto_sensitivity),
            _ => (-42.0, 250, prefs.voice_auto_sensitivity),
        };

    let mut initial_ui_state = UiRtcState {
        voice_profile: from_voice_profile(prefs.voice_profile),
        voice_input_mode: from_voice_input_mode(prefs.voice_input_mode),
        last_vad_threshold_dbfs,
        last_vad_holdover_ms,
        last_vad_auto_sensitivity,
        hardware: from_hardware_caps(&hardware_caps),
        graphics_prefs: from_graphics_prefs(&prefs, active_startup_gpu_id.clone()),
        selected_audio_input: prefs.selected_audio_input.clone(),
        selected_audio_output: prefs.selected_audio_output.clone(),
        noise_suppression_enabled: prefs.noise_suppression_enabled,
        auto_watch_screenshares: prefs.auto_watch_screenshares,
        screenshare_audio_filter: from_screenshare_audio_filter(&prefs.screenshare_audio_filter),
        quick_share: prefs.quick_share.sanitized(),
        mic_input_gain: validate_mic_input_gain(prefs.mic_input_gain),
        soundboard_master_volume: validate_soundboard_volume(prefs.soundboard_master_volume)
            .unwrap_or(DEFAULT_SOUNDBOARD_MASTER_VOLUME),
        soundboard_muted_users: prefs.soundboard_muted_users.clone(),
        cue_sounds_volume: sanitize_cue_sounds_volume(prefs.cue_sounds_volume),
        cue_join_leave_enabled: prefs.cue_join_leave_enabled,
        cue_mute_deafen_enabled: prefs.cue_mute_deafen_enabled,
        cue_ringtone_enabled: prefs.cue_ringtone_enabled,
        ..Default::default()
    };
    if let Some(trigger) = prefs
        .ptt_preferred_trigger
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        initial_ui_state.ptt_config.preferred_trigger = trigger.to_owned();
    }

    let seed_state = initial_ui_state.clone();
    let handle = bg_runtime.spawn(run_rtc_host_loop(
        view_endpoints,
        store_dir,
        hardware_caps,
        runtime_encoders,
        prefs,
        active_startup_gpu_id,
        seed_state,
        matrix_backend,
        media_cache,
        draft_watch_rx,
        tray_watch_rx,
        status_watch_rx,
        call_mod_rx,
        ringtone_settings_tx,
    ));

    (view_bridge, initial_ui_state, handle)
}

#[allow(clippy::too_many_arguments)]
async fn run_rtc_host_loop(
    endpoints: RtcViewWorkerEndpoints,
    store_dir: PathBuf,
    mut hardware_caps: HardwareCapabilities,
    mut runtime_encoders: LazyRuntimeEncoders,
    mut prefs: PersistedRtcPrefs,
    active_startup_gpu_id: Option<String>,
    mut ui_state: UiRtcState,
    matrix_backend: Arc<MatrixSdkBackend>,
    media_cache: Arc<SplitMediaCache>,
    mut draft_watch_rx: tokio::sync::watch::Receiver<BTreeMap<String, RoomDraft>>,
    mut tray_watch_rx: tokio::sync::watch::Receiver<bool>,
    mut status_watch_rx: tokio::sync::watch::Receiver<ratrix_core::SelectableUserStatus>,
    call_mod_rx: flume::Receiver<LocalCallModerationUpdate>,
    ringtone_settings_tx: tokio::sync::watch::Sender<(f32, bool)>,
) {
    let (rtc_bridge, rtc_endpoints) = create_rtc_bridge();
    let (quick_share_token_tx, quick_share_token_rx) = flume::bounded::<Option<String>>(8);
    let selection = Arc::new(StdMutex::new(CaptureSelectionState {
        audio_filter: prefs.screenshare_audio_filter.sanitized(),
        quick_share_restore_token: prefs.quick_share.wayland_quick_share_restore_token.clone(),
        ..Default::default()
    }));
    let screenshare_provider = Arc::new(PlatformScreenshareProvider::new(
        Arc::clone(&selection),
        quick_share_token_tx.clone(),
    ));
    let audio_selection = Arc::new(StdMutex::new(AudioDeviceSelection {
        input_device: prefs.selected_audio_input.clone(),
        output_device: prefs.selected_audio_output.clone(),
        mic_input_gain: validate_mic_input_gain(prefs.mic_input_gain),
        noise_suppression_enabled: prefs.noise_suppression_enabled,
        aec_enabled: prefs.voice_profile.params().echo_cancellation,
        mic_testing_active: false,
    }));
    let soundboard_reverse_tap = SoundboardReverseTap::new();

    // Refresh the hardware-probe audio devices and add live CPAL enumeration without blocking
    // startup.
    refresh_audio_devices(&mut hardware_caps, &mut ui_state).await;
    let _ = endpoints
        .evt_tx
        .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));

    let signalling = match MatrixSdkSignalling::new(Arc::clone(&matrix_backend)) {
        Ok(sig) => Arc::new(sig),
        Err(err) => {
            tracing::error!(%err, "Failed initializing MatrixSdkSignalling; RTC host exiting");
            return;
        }
    };
    let jwt_exchanger = match ReqwestJwtExchanger::new() {
        Ok(jwt) => Arc::new(jwt),
        Err(err) => {
            tracing::error!(%err, "Failed initializing ReqwestJwtExchanger; RTC host exiting");
            return;
        }
    };

    let audio_device = Arc::new(CpalAudioDevice::with_selection(Arc::clone(
        &audio_selection,
    )));
    let actor_task = tokio::spawn(run_rtc_actor(
        rtc_endpoints,
        signalling,
        jwt_exchanger,
        Arc::new(LiveKitTransport),
        Arc::clone(&audio_device),
        Arc::new(StaticHardwareProbe(hardware_caps.clone())),
        RtcActorOptions::<NoopPttBackend, PlatformScreenshareProvider>::with_screenshare(
            screenshare_provider,
        )
        .with_soundboard_reverse_tap(soundboard_reverse_tap.clone()),
    ));

    // Seed actor with persisted VoiceProfile, VoiceInputMode, auto-watch, and soundboard volume/mutes.
    rtc_bridge.send(RtcCommand::SetVoiceProfile(prefs.voice_profile));
    rtc_bridge.send(RtcCommand::SetVoiceInputMode(prefs.voice_input_mode));
    rtc_bridge.send(RtcCommand::SetAutoWatchScreenshares(
        prefs.auto_watch_screenshares,
    ));
    rtc_bridge.send(RtcCommand::UpdateScreenshareAudioFilter(
        prefs.screenshare_audio_filter.sanitized(),
    ));
    rtc_bridge.send(RtcCommand::SetSoundboardMasterVolume(
        ui_state.soundboard_master_volume,
    ));
    for user_id in &prefs.soundboard_muted_users {
        rtc_bridge.send(RtcCommand::SetParticipantSoundboardMuted {
            user_id: user_id.clone(),
            muted: true,
        });
    }
    if !prefs.participant_volumes.is_empty() {
        rtc_bridge.send(RtcCommand::HydrateParticipantVolumes {
            overrides: prefs.rtc_volume_overrides(),
        });
    }

    let mut ptt_session: Option<GlobalPttSession> = None;
    let mut global_hotkeys_session: Option<GlobalHotkeysSession> = None;
    let mut last_global_hotkey_specs: Vec<GlobalHotkeySpec> = Vec::new();
    let mut hotkey_dedup = GlobalHotkeyDeduplicator::default();
    let mut video_forwarders: HashMap<(String, String), (UiVideoFrameSender, JoinHandle<()>)> =
        HashMap::new();
    let local_preview_enabled = Arc::new(AtomicBool::new(true));
    let mic_meter_detail_active = Arc::new(AtomicBool::new(false));
    let mut local_preview_forwarder: Option<(UiVideoFrameSender, JoinHandle<()>)> = None;
    let mut soundboard_slot = LazySoundboardSlot::<SoundboardPlaybackHandle>::new(
        ui_state.soundboard_master_volume,
        ui_state.deafened,
        prefs.selected_audio_output.clone(),
    )
    .with_reverse_tap(soundboard_reverse_tap);
    let (sb_open_tx, mut sb_open_rx) =
        mpsc::channel::<(u64, Result<SoundboardPlaybackHandle, RtcError>)>(4);
    let mut soundboard_lru =
        DecodedClipLru::new(DECODED_CLIP_LRU_MAX_ENTRIES, DECODED_CLIP_LRU_MAX_BYTES);
    let fetch_semaphore = Arc::new(Semaphore::new(SOUNDBOARD_FETCH_CONCURRENCY));
    let (decoded_tx, mut decoded_rx) = mpsc::channel::<DecodedPlayJob>(16);
    let mut idle_mic_stop_tx: Option<oneshot::Sender<()>> = None;
    let mut idle_mic_task: Option<JoinHandle<()>> = None;
    let idle_mic_loopback_enabled = Arc::new(AtomicBool::new(false));
    let (idle_meter_tx, idle_meter_rx) = flume::bounded::<UiMicMeter>(16);
    let idle_voice_gate = Arc::new(StdMutex::new(VoiceGate::new(prefs.voice_input_mode)));
    let mut last_call_mic_meter = UiMicMeter::default();
    let mut volume_prefs_dirty = false;
    let mut volume_prefs_flush_deadline: Option<tokio::time::Instant> = None;
    let mut draft_watch_closed = false;
    let mut tray_watch_closed = false;
    let mut status_watch_closed = false;
    let mut call_mod_rx_closed = false;
    let mut cached_room_power_levels: HashMap<String, (i64, i64, i64)> = HashMap::new();
    let mut cue_tracker = CallCueTracker::new();
    let mut one_shot_cues = OneShotCueController::new_cpal(Arc::clone(&audio_selection));

    let mut audio_device_watch_state = AudioDeviceWatchState::from_devices(
        &hardware_caps.audio_inputs,
        &hardware_caps.audio_outputs,
    );
    let mut audio_device_watcher: Option<AudioDeviceWatcherHandle> =
        match start_platform_audio_device_watcher() {
            Ok(handle) => Some(handle),
            Err(err) => {
                tracing::warn!(%err, "Audio device watcher unavailable; relying on manual refresh");
                None
            }
        };
    let audio_device_watch_rx = audio_device_watcher.as_ref().map(|w| w.receiver());

    // Activate any persisted opt-in global hotkeys on startup (strict zero-overhead fast path
    // when `prefs.keybindings.global_enabled` is empty: spawns zero threads/connections/sessions).
    {
        let desired_specs = build_desired_global_hotkey_specs(
            &prefs.keybindings,
            prefs.voice_input_mode,
            false,
            &ui_state.ptt_config.preferred_trigger,
            unifies_ptt_in_global_hotkeys_session(),
        );
        if sync_host_global_hotkeys_session(
            desired_specs,
            &mut last_global_hotkey_specs,
            &mut ui_state.global_hotkeys_status,
            &mut ui_state.ptt_config,
            &mut global_hotkeys_session,
            false,
        )
        .await
        {
            let _ = endpoints
                .evt_tx
                .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
        }
    }

    // The first-run dual-GPU prompt lists encoders immediately, so reconcile up front for it.
    if ratrix_ui::rtc_bridge::should_show_dual_gpu_modal(
        &ui_state.hardware,
        &ui_state.graphics_prefs,
    ) {
        ensure_runtime_encoders_reconciled(
            &mut runtime_encoders,
            RuntimeEncoderReconcileCtx {
                hardware_caps: &mut hardware_caps,
                prefs: &mut prefs,
                ui_state: &mut ui_state,
                store_dir: &store_dir,
                active_startup_gpu_id: &active_startup_gpu_id,
                rtc_bridge: &rtc_bridge,
                evt_tx: &endpoints.evt_tx,
            },
        )
        .await;
    }

    // Capture and app-audio targets are discovered lazily when opening the Encoder Rack,
    // clicking Refresh Sources, or starting/updating a screenshare so Ratrix stays idle on launch.
    loop {
        tokio::select! {
            biased;
            cmd_res = endpoints.cmd_rx.recv_async() => {
                let Ok(cmd) = cmd_res else {
                    if drain_watched_prefs(
                        &mut draft_watch_rx,
                        &mut tray_watch_rx,
                        &mut status_watch_rx,
                        &mut prefs,
                    ) {
                        volume_prefs_dirty = true;
                    }
                    if volume_prefs_dirty {
                        flush_volume_prefs_blocking(&store_dir, &prefs).await;
                    }
                    rtc_bridge.send(RtcCommand::Shutdown);
                    break;
                };
                if view_command_needs_runtime_encoders(&cmd) {
                    ensure_runtime_encoders_reconciled(
                        &mut runtime_encoders,
                        RuntimeEncoderReconcileCtx {
                            hardware_caps: &mut hardware_caps,
                            prefs: &mut prefs,
                            ui_state: &mut ui_state,
                            store_dir: &store_dir,
                            active_startup_gpu_id: &active_startup_gpu_id,
                            rtc_bridge: &rtc_bridge,
                            evt_tx: &endpoints.evt_tx,
                        },
                    )
                    .await;
                }
                match cmd {
                    RtcViewCommand::ProbeRuntimeEncoders => {}
                    RtcViewCommand::JoinCall { room_id } => {
                        idle_mic_loopback_enabled.store(false, Ordering::Release);
                        ui_state.mic_test_loopback = false;
                        stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                        if !ui_state.connection.is_active() {
                            soundboard_slot.reset().await;
                            soundboard_lru.clear();
                            abort_all_video_forwarders(&mut video_forwarders);
                            abort_local_preview_forwarder(
                                &mut local_preview_forwarder,
                                Some(&endpoints.evt_tx),
                            );
                        }
                        if !prefs.participant_volumes.is_empty() {
                            rtc_bridge.send(RtcCommand::HydrateParticipantVolumes {
                                overrides: prefs.rtc_volume_overrides(),
                            });
                        }
                        if let Some((local_power_level, events_default, call_member_level)) =
                            hydrate_room_power_levels_for_join(
                                &matrix_backend,
                                &mut cached_room_power_levels,
                                &room_id,
                            )
                            .await
                        {
                            rtc_bridge.send(RtcCommand::EnforceRoomModeration(
                                RtcRoomModerationEvent::PowerLevelsUpdated {
                                    room_id: room_id.clone(),
                                    local_power_level,
                                    events_default,
                                    call_member_level,
                                },
                            ));
                        }
                        matrix_backend.set_local_call_room(Some(room_id.clone()));
                        rtc_bridge.send(RtcCommand::JoinCall { room_id });
                        if !unifies_ptt_in_global_hotkeys_session() {
                            sync_host_ptt_session(
                                prefs.voice_input_mode,
                                true,
                                &mut ui_state.ptt_config,
                                &mut ptt_session,
                            )
                            .await;
                        } else {
                            let desired_specs = build_desired_global_hotkey_specs(
                                &prefs.keybindings,
                                prefs.voice_input_mode,
                                true,
                                &ui_state.ptt_config.preferred_trigger,
                                true,
                            );
                            let _ = sync_host_global_hotkeys_session(
                                desired_specs,
                                &mut last_global_hotkey_specs,
                                &mut ui_state.global_hotkeys_status,
                                &mut ui_state.ptt_config,
                                &mut global_hotkeys_session,
                                false,
                            )
                            .await;
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::ForceJoinCall { room_id } => {
                        idle_mic_loopback_enabled.store(false, Ordering::Release);
                        ui_state.mic_test_loopback = false;
                        stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                        if !ui_state.connection.is_active() {
                            soundboard_slot.reset().await;
                            soundboard_lru.clear();
                            abort_all_video_forwarders(&mut video_forwarders);
                            abort_local_preview_forwarder(
                                &mut local_preview_forwarder,
                                Some(&endpoints.evt_tx),
                            );
                        }
                        if !prefs.participant_volumes.is_empty() {
                            rtc_bridge.send(RtcCommand::HydrateParticipantVolumes {
                                overrides: prefs.rtc_volume_overrides(),
                            });
                        }
                        if let Some((local_power_level, events_default, call_member_level)) =
                            hydrate_room_power_levels_for_join(
                                &matrix_backend,
                                &mut cached_room_power_levels,
                                &room_id,
                            )
                            .await
                        {
                            rtc_bridge.send(RtcCommand::EnforceRoomModeration(
                                RtcRoomModerationEvent::PowerLevelsUpdated {
                                    room_id: room_id.clone(),
                                    local_power_level,
                                    events_default,
                                    call_member_level,
                                },
                            ));
                        }
                        matrix_backend.set_local_call_room(Some(room_id.clone()));
                        rtc_bridge.send(RtcCommand::ForceJoinCall { room_id });
                        if !unifies_ptt_in_global_hotkeys_session() {
                            sync_host_ptt_session(
                                prefs.voice_input_mode,
                                true,
                                &mut ui_state.ptt_config,
                                &mut ptt_session,
                            )
                            .await;
                        } else {
                            let desired_specs = build_desired_global_hotkey_specs(
                                &prefs.keybindings,
                                prefs.voice_input_mode,
                                true,
                                &ui_state.ptt_config.preferred_trigger,
                                true,
                            );
                            let _ = sync_host_global_hotkeys_session(
                                desired_specs,
                                &mut last_global_hotkey_specs,
                                &mut ui_state.global_hotkeys_status,
                                &mut ui_state.ptt_config,
                                &mut global_hotkeys_session,
                                false,
                            )
                            .await;
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::CancelTakeoverPrompt => {
                        ui_state.pending_takeover_prompt = None;
                        rtc_bridge.send(RtcCommand::CancelTakeoverPrompt);
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::DismissCallNotice => {
                        ui_state.call_notice = None;
                        rtc_bridge.send(RtcCommand::DismissCallNotice);
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::LeaveCall => {
                        if volume_prefs_dirty {
                            flush_volume_prefs_blocking(&store_dir, &prefs).await;
                            volume_prefs_dirty = false;
                            volume_prefs_flush_deadline = None;
                        }
                        let leave_cue = cue_tracker.on_local_disconnected(
                            ui_state.deafened,
                            &cue_settings_from_prefs(&prefs),
                        );
                        clear_portal_restore_token(&selection);
                        clear_synthetic_capture(&selection);
                        clear_discovered_targets(&selection);
                        soundboard_slot.reset().await;
                        soundboard_lru.clear();
                        if let Some(decision) = leave_cue {
                            one_shot_cues
                                .enqueue(vec![decision.cue.as_decoded_clip()], decision.gain)
                                .await;
                        }
                        abort_all_video_forwarders(&mut video_forwarders);
                        abort_local_preview_forwarder(
                            &mut local_preview_forwarder,
                            Some(&endpoints.evt_tx),
                        );
                        rtc_bridge.send(RtcCommand::LeaveCall);
                        if !last_call_mic_meter.testing_idle_mic {
                            if !unifies_ptt_in_global_hotkeys_session() {
                                stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                            } else {
                                let desired_specs = build_desired_global_hotkey_specs(
                                    &prefs.keybindings,
                                    prefs.voice_input_mode,
                                    idle_mic_task.is_some(),
                                    &ui_state.ptt_config.preferred_trigger,
                                    true,
                                );
                                let _ = sync_host_global_hotkeys_session(
                                    desired_specs,
                                    &mut last_global_hotkey_specs,
                                    &mut ui_state.global_hotkeys_status,
                                    &mut ui_state.ptt_config,
                                    &mut global_hotkeys_session,
                                    false,
                                )
                                .await;
                            }
                        }
                    }
                    RtcViewCommand::SetMicMuted(muted) => {
                        rtc_bridge.send(RtcCommand::SetMicMuted(muted));
                    }
                    RtcViewCommand::SetDeafened(deafened) => {
                        // Let RtcEvent::StateChanged remain the single authoritative cue trigger
                        // so simultaneous deafen + auto-mic-mute transitions emit exactly one cue.
                        soundboard_slot.set_deafened(deafened);
                        rtc_bridge.send(RtcCommand::SetDeafened(deafened));
                    }
                    RtcViewCommand::SetVoiceProfile(profile) => {
                        let core_profile = to_voice_profile(profile);
                        prefs.voice_profile = core_profile;
                        prefs.voice_profile_balanced_default_migrated = true;
                        sync_audio_selection_voice_profile(&audio_selection, core_profile);
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting voice_profile");
                        }
                        ui_state.voice_profile = profile;
                        rtc_bridge.send(RtcCommand::SetVoiceProfile(core_profile));
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetVoiceInputMode(mode) => {
                        let core_mode = to_voice_input_mode(mode);
                        if let Err(err) = core_mode.validate() {
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                scope: "voice_input_mode".to_owned(),
                                message: err.to_string(),
                            });
                            continue;
                        }
                        prefs.voice_input_mode = core_mode;
                        if let UiVoiceInputMode::VoiceActivity {
                            threshold_dbfs,
                            holdover_ms,
                            auto_sensitivity,
                        } = mode
                        {
                            prefs.voice_auto_sensitivity = auto_sensitivity;
                            ui_state.last_vad_threshold_dbfs = threshold_dbfs;
                            ui_state.last_vad_holdover_ms = holdover_ms;
                            ui_state.last_vad_auto_sensitivity = auto_sensitivity;
                        }
                        lock_unpoisoned(&idle_voice_gate).set_mode(core_mode);
                        volume_prefs_dirty = true;
                        volume_prefs_flush_deadline = Some(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                        );
                        ui_state.voice_input_mode = mode;
                        rtc_bridge.send(RtcCommand::SetVoiceInputMode(core_mode));
                        let ptt_should_run =
                            ui_state.connection.is_active() || idle_mic_task.is_some();
                        if !unifies_ptt_in_global_hotkeys_session() {
                            sync_host_ptt_session(
                                core_mode,
                                ptt_should_run,
                                &mut ui_state.ptt_config,
                                &mut ptt_session,
                            )
                            .await;
                        } else {
                            let desired_specs = build_desired_global_hotkey_specs(
                                &prefs.keybindings,
                                core_mode,
                                ptt_should_run,
                                &ui_state.ptt_config.preferred_trigger,
                                true,
                            );
                            let _ = sync_host_global_hotkeys_session(
                                desired_specs,
                                &mut last_global_hotkey_specs,
                                &mut ui_state.global_hotkeys_status,
                                &mut ui_state.ptt_config,
                                &mut global_hotkeys_session,
                                false,
                            )
                            .await;
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetPttShortcut(trigger) => {
                        let trimmed = trigger.trim().to_owned();
                        prefs.ptt_preferred_trigger = if trimmed.is_empty() {
                            None
                        } else {
                            Some(trimmed.clone())
                        };
                        prefs
                            .keybindings
                            .sync_ptt_trigger(prefs.ptt_preferred_trigger.as_deref());
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting ptt_preferred_trigger");
                        }
                        if !trimmed.is_empty() {
                            ui_state.ptt_config.preferred_trigger = trimmed;
                        }
                        // Force re-bind if PTT session is currently active or user wants to verify binding now.
                        let ptt_should_run =
                            ui_state.connection.is_active() || idle_mic_task.is_some();
                        if !unifies_ptt_in_global_hotkeys_session() {
                            stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                            sync_host_ptt_session(
                                prefs.voice_input_mode,
                                ptt_should_run,
                                &mut ui_state.ptt_config,
                                &mut ptt_session,
                            )
                            .await;
                        } else {
                            let desired_specs = build_desired_global_hotkey_specs(
                                &prefs.keybindings,
                                prefs.voice_input_mode,
                                ptt_should_run,
                                &ui_state.ptt_config.preferred_trigger,
                                true,
                            );
                            let _ = sync_host_global_hotkeys_session(
                                desired_specs,
                                &mut last_global_hotkey_specs,
                                &mut ui_state.global_hotkeys_status,
                                &mut ui_state.ptt_config,
                                &mut global_hotkeys_session,
                                true,
                            )
                            .await;
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetKeybindings(mut keybindings) => {
                        keybindings.merge_missing_defaults();
                        let ptt_trigger = keybindings
                            .get(KeybindAction::PushToTalk)
                            .map(ratrix_ui::KeyChord::to_ptt_trigger_string);
                        let ptt_changed = prefs.ptt_preferred_trigger != ptt_trigger;
                        prefs.keybindings = keybindings;
                        if ptt_changed {
                            prefs.ptt_preferred_trigger = ptt_trigger.clone();
                            if let Some(trig) = ptt_trigger {
                                ui_state.ptt_config.preferred_trigger = trig;
                            }
                        }
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting keybindings");
                        }
                        let ptt_should_run =
                            ui_state.connection.is_active() || idle_mic_task.is_some();
                        let mut status_changed = false;
                        if ptt_changed && !unifies_ptt_in_global_hotkeys_session() {
                            stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                            sync_host_ptt_session(
                                prefs.voice_input_mode,
                                ptt_should_run,
                                &mut ui_state.ptt_config,
                                &mut ptt_session,
                            )
                            .await;
                            status_changed = true;
                        }
                        let desired_specs = build_desired_global_hotkey_specs(
                            &prefs.keybindings,
                            prefs.voice_input_mode,
                            ptt_should_run,
                            &ui_state.ptt_config.preferred_trigger,
                            unifies_ptt_in_global_hotkeys_session(),
                        );
                        status_changed |= sync_host_global_hotkeys_session(
                            desired_specs,
                            &mut last_global_hotkey_specs,
                            &mut ui_state.global_hotkeys_status,
                            &mut ui_state.ptt_config,
                            &mut global_hotkeys_session,
                            false,
                        )
                        .await;
                        if status_changed {
                            let _ = endpoints
                                .evt_tx
                                .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                    }
                    RtcViewCommand::TriggerKeybindAction(action) => {
                        if hotkey_dedup.should_accept(action, HotkeyTriggerSource::InApp) {
                            match action {
                                KeybindAction::ToggleMute if ui_state.connection.is_active() => {
                                    rtc_bridge.send(RtcCommand::SetMicMuted(!ui_state.mic_muted));
                                }
                                KeybindAction::ToggleDeafen if ui_state.connection.is_active() => {
                                    let next = !ui_state.deafened;
                                    soundboard_slot.set_deafened(next);
                                    rtc_bridge.send(RtcCommand::SetDeafened(next));
                                }
                                KeybindAction::DisconnectCall
                                    if ui_state.connection.is_active() =>
                                {
                                    if volume_prefs_dirty {
                                        flush_volume_prefs_blocking(&store_dir, &prefs).await;
                                        volume_prefs_dirty = false;
                                        volume_prefs_flush_deadline = None;
                                    }
                                    let leave_cue = cue_tracker.on_local_disconnected(
                                        ui_state.deafened,
                                        &cue_settings_from_prefs(&prefs),
                                    );
                                    clear_portal_restore_token(&selection);
                                    clear_synthetic_capture(&selection);
                                    clear_discovered_targets(&selection);
                                    soundboard_slot.reset().await;
                                    soundboard_lru.clear();
                                    if let Some(decision) = leave_cue {
                                        one_shot_cues
                                            .enqueue(
                                                vec![decision.cue.as_decoded_clip()],
                                                decision.gain,
                                            )
                                            .await;
                                    }
                                    abort_all_video_forwarders(&mut video_forwarders);
                                    abort_local_preview_forwarder(
                                        &mut local_preview_forwarder,
                                        Some(&endpoints.evt_tx),
                                    );
                                    rtc_bridge.send(RtcCommand::LeaveCall);
                                    if !last_call_mic_meter.testing_idle_mic {
                                        if !unifies_ptt_in_global_hotkeys_session() {
                                            stop_host_ptt(
                                                &mut ptt_session,
                                                &mut ui_state.ptt_config,
                                            )
                                            .await;
                                        } else {
                                            let desired_specs = build_desired_global_hotkey_specs(
                                                &prefs.keybindings,
                                                prefs.voice_input_mode,
                                                idle_mic_task.is_some(),
                                                &ui_state.ptt_config.preferred_trigger,
                                                true,
                                            );
                                            let _ = sync_host_global_hotkeys_session(
                                                desired_specs,
                                                &mut last_global_hotkey_specs,
                                                &mut ui_state.global_hotkeys_status,
                                                &mut ui_state.ptt_config,
                                                &mut global_hotkeys_session,
                                                false,
                                            )
                                            .await;
                                        }
                                    }
                                }
                                KeybindAction::ToggleScreenshare => {
                                    if ui_state.connection.is_active()
                                        && ui_state.active_screenshare.is_none()
                                        && needs_lazy_target_discovery(&selection)
                                    {
                                        refresh_targets(&selection, &mut ui_state).await;
                                        let _ = endpoints.evt_tx.try_send(
                                            RtcViewEvent::StateChanged(Arc::new(ui_state.clone())),
                                        );
                                    }
                                    match resolve_toggle_screenshare_decision(
                                        ui_state.connection.is_active(),
                                        ui_state.active_screenshare.is_some(),
                                        &prefs.quick_share,
                                        &ui_state.hardware,
                                        &ui_state.capture_targets,
                                    ) {
                                        Some(QuickShareToggleDecision::Stop) => {
                                            clear_portal_restore_token(&selection);
                                            clear_synthetic_capture(&selection);
                                            abort_local_preview_forwarder(
                                                &mut local_preview_forwarder,
                                                Some(&endpoints.evt_tx),
                                            );
                                            rtc_bridge.send(RtcCommand::StopScreenshare);
                                        }
                                        Some(QuickShareToggleDecision::Start(ui_cfg)) => {
                                            dispatch_quick_share_start(
                                                ui_cfg,
                                                &prefs,
                                                &selection,
                                                &rtc_bridge,
                                            );
                                        }
                                        None => {}
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    RtcViewCommand::ConfigureGlobalHotkeysInPortal => {
                        if let Some(ref sess) = global_hotkeys_session {
                            if let Err(err) = sess.open_portal_configuration().await {
                                tracing::info!(
                                    %err,
                                    "Wayland GlobalShortcuts portal configuration request did not open"
                                );
                            }
                        }
                    }
                    RtcViewCommand::SetPttPressed(pressed) => {
                        lock_unpoisoned(&idle_voice_gate).set_ptt_pressed(pressed, now_ms());
                        rtc_bridge.send(RtcCommand::SetPttPressed(pressed));
                    }
                    RtcViewCommand::SetIdleMicTest(enable) => {
                        if ui_state.connection.is_active() {
                            if !enable {
                                idle_mic_loopback_enabled.store(false, Ordering::Release);
                                ui_state.mic_test_loopback = false;
                            }
                            rtc_bridge.send(RtcCommand::SetMicTestingState {
                                active: enable,
                                loopback: enable && ui_state.mic_test_loopback,
                            });
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        } else if enable && idle_mic_task.is_none() {
                            match start_idle_mic_test(
                                Arc::clone(&audio_selection),
                                Arc::clone(&idle_voice_gate),
                                Arc::clone(&idle_mic_loopback_enabled),
                                idle_meter_tx.clone(),
                                endpoints.evt_tx.clone(),
                            ).await {
                                Ok((stop_tx, task)) => {
                                    idle_mic_stop_tx = Some(stop_tx);
                                    idle_mic_task = Some(task);
                                    if !unifies_ptt_in_global_hotkeys_session() {
                                        sync_host_ptt_session(
                                            prefs.voice_input_mode,
                                            true,
                                            &mut ui_state.ptt_config,
                                            &mut ptt_session,
                                        )
                                        .await;
                                    } else {
                                        let desired_specs = build_desired_global_hotkey_specs(
                                            &prefs.keybindings,
                                            prefs.voice_input_mode,
                                            true,
                                            &ui_state.ptt_config.preferred_trigger,
                                            true,
                                        );
                                        if sync_host_global_hotkeys_session(
                                            desired_specs,
                                            &mut last_global_hotkey_specs,
                                            &mut ui_state.global_hotkeys_status,
                                            &mut ui_state.ptt_config,
                                            &mut global_hotkeys_session,
                                            false,
                                        )
                                        .await
                                        {
                                            let _ = endpoints.evt_tx.try_send(
                                                RtcViewEvent::StateChanged(Arc::new(
                                                    ui_state.clone(),
                                                )),
                                            );
                                        }
                                    }
                                }
                                Err(err) => {
                                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                        scope: "mic_test".to_owned(),
                                        message: err,
                                    });
                                }
                            }
                        } else if !enable {
                            idle_mic_loopback_enabled.store(false, Ordering::Release);
                            ui_state.mic_test_loopback = false;
                            stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                            if !ui_state.connection.is_active() {
                                if !unifies_ptt_in_global_hotkeys_session() {
                                    stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                                } else {
                                    let desired_specs = build_desired_global_hotkey_specs(
                                        &prefs.keybindings,
                                        prefs.voice_input_mode,
                                        false,
                                        &ui_state.ptt_config.preferred_trigger,
                                        true,
                                    );
                                    let _ = sync_host_global_hotkeys_session(
                                        desired_specs,
                                        &mut last_global_hotkey_specs,
                                        &mut ui_state.global_hotkeys_status,
                                        &mut ui_state.ptt_config,
                                        &mut global_hotkeys_session,
                                        false,
                                    )
                                    .await;
                                }
                            }
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                    }
                    RtcViewCommand::SetMicTestLoopback(enabled) => {
                        ui_state.mic_test_loopback = enabled;
                        idle_mic_loopback_enabled.store(enabled, Ordering::Release);
                        if ui_state.connection.is_active() && ui_state.local_testing_mic {
                            rtc_bridge.send(RtcCommand::SetMicTestingState {
                                active: true,
                                loopback: enabled,
                            });
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetMicMeterStreaming(enabled) => {
                        mic_meter_detail_active.store(enabled, Ordering::Release);
                        rtc_bridge.send(RtcCommand::SetMicMeterStreaming(enabled));
                    }
                    RtcViewCommand::SetAudioInputDevice(device_name) => {
                        let normalized = device_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty());
                        prefs.selected_audio_input = normalized.clone();
                        lock_unpoisoned(&audio_selection).input_device = normalized.clone();
                        ui_state.selected_audio_input = normalized.clone();
                        audio_device_watch_state.note_explicit_selection(AudioDeviceDirection::Input);
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting selected_audio_input");
                        }
                        rtc_bridge.send(RtcCommand::SetAudioInputDevice(normalized));
                        if idle_mic_task.is_some() {
                            stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                            match start_idle_mic_test(
                                Arc::clone(&audio_selection),
                                Arc::clone(&idle_voice_gate),
                                Arc::clone(&idle_mic_loopback_enabled),
                                idle_meter_tx.clone(),
                                endpoints.evt_tx.clone(),
                            ).await {
                                Ok((stop_tx, task)) => {
                                    idle_mic_stop_tx = Some(stop_tx);
                                    idle_mic_task = Some(task);
                                }
                                Err(err) => {
                                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                        scope: "mic_test".to_owned(),
                                        message: err,
                                    });
                                }
                            }
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetAudioOutputDevice(device_name) => {
                        let normalized = device_name
                            .map(|s| s.trim().to_owned())
                            .filter(|s| !s.is_empty());
                        prefs.selected_audio_output = normalized.clone();
                        lock_unpoisoned(&audio_selection).output_device = normalized.clone();
                        ui_state.selected_audio_output = normalized.clone();
                        audio_device_watch_state.note_explicit_selection(AudioDeviceDirection::Output);
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting selected_audio_output");
                        }
                        rtc_bridge.send(RtcCommand::SetAudioOutputDevice(normalized.clone()));
                        if soundboard_slot.update_output_device(normalized).await {
                            spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetNoiseSuppressionEnabled(enabled) => {
                        prefs.noise_suppression_enabled = enabled;
                        prefs.noise_suppression_default_on_migrated = true;
                        lock_unpoisoned(&audio_selection).noise_suppression_enabled = enabled;
                        ui_state.noise_suppression_enabled = enabled;
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting noise_suppression_enabled");
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetAutoWatchScreenshares(enabled) => {
                        let changed = prefs.auto_watch_screenshares != enabled;
                        prefs.auto_watch_screenshares = enabled;
                        ui_state.auto_watch_screenshares = enabled;
                        if changed {
                            tracing::info!(enabled, "RTC auto_watch_screenshares updated");
                        }
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting auto_watch_screenshares");
                        }
                        rtc_bridge.send(RtcCommand::SetAutoWatchScreenshares(enabled));
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetMicInputGain(gain) => {
                        let clamped = validate_mic_input_gain(gain);
                        prefs.mic_input_gain = clamped;
                        lock_unpoisoned(&audio_selection).mic_input_gain = clamped;
                        ui_state.mic_input_gain = clamped;
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting mic_input_gain");
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetCueSoundsVolume(volume) => {
                        let clamped = sanitize_cue_sounds_volume(volume);
                        prefs.cue_sounds_volume = clamped;
                        ui_state.cue_sounds_volume = clamped;
                        let _ = ringtone_settings_tx.send((clamped, prefs.cue_ringtone_enabled));
                        volume_prefs_dirty = true;
                        volume_prefs_flush_deadline = Some(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                        );
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetCueJoinLeaveEnabled(enabled) => {
                        prefs.cue_join_leave_enabled = enabled;
                        ui_state.cue_join_leave_enabled = enabled;
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting cue_join_leave_enabled");
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetCueMuteDeafenEnabled(enabled) => {
                        prefs.cue_mute_deafen_enabled = enabled;
                        ui_state.cue_mute_deafen_enabled = enabled;
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting cue_mute_deafen_enabled");
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetCueRingtoneEnabled(enabled) => {
                        prefs.cue_ringtone_enabled = enabled;
                        ui_state.cue_ringtone_enabled = enabled;
                        let _ = ringtone_settings_tx.send((prefs.cue_sounds_volume, enabled));
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting cue_ringtone_enabled");
                        }
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::PreviewCallCue(preview) => {
                        let gain = sanitize_cue_sounds_volume(prefs.cue_sounds_volume);
                        if gain > 0.0 {
                            let in_call = matches!(
                                ui_state.connection,
                                UiCallConnectionState::Connected
                            );
                            if in_call {
                                let clip = match preview {
                                    UiCallCuePreview::JoinLeave => CallCue::UserJoin.as_decoded_clip(),
                                    UiCallCuePreview::MuteUnmute => CallCue::MicUnmute.as_decoded_clip(),
                                    UiCallCuePreview::Ringtone => CallCue::RingIncoming.preview_clip(),
                                };
                                if !play_in_call_cue_clip(
                                    Arc::clone(&clip),
                                    gain,
                                    true,
                                    audio_device.as_ref(),
                                ) {
                                    one_shot_cues.enqueue(vec![clip], gain).await;
                                }
                            } else {
                                let clips = match preview {
                                    UiCallCuePreview::JoinLeave => vec![
                                        CallCue::UserJoin.as_decoded_clip(),
                                        CallCue::UserLeave.as_decoded_clip(),
                                    ],
                                    UiCallCuePreview::MuteUnmute => vec![
                                        CallCue::MicMute.as_decoded_clip(),
                                        CallCue::MicUnmute.as_decoded_clip(),
                                    ],
                                    UiCallCuePreview::Ringtone => {
                                        vec![CallCue::RingIncoming.preview_clip()]
                                    }
                                };
                                one_shot_cues.enqueue(clips, gain).await;
                            }
                        }
                    }
                    RtcViewCommand::RefreshAudioDevices => {
                        refresh_audio_devices(&mut hardware_caps, &mut ui_state).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::ResetAudioDefaults => {
                        prefs.reset_audio_defaults();
                        volume_prefs_dirty = false;
                        volume_prefs_flush_deadline = None;
                        flush_volume_prefs_blocking(&store_dir, &prefs).await;
                        {
                            let mut sel = lock_unpoisoned(&audio_selection);
                            sel.input_device = None;
                            sel.output_device = None;
                            sel.mic_input_gain = DEFAULT_MIC_INPUT_GAIN;
                            sel.noise_suppression_enabled = true;
                            sel.aec_enabled = prefs.voice_profile.params().echo_cancellation;
                        }
                        lock_unpoisoned(&idle_voice_gate).set_mode(prefs.voice_input_mode);
                        ui_state.selected_audio_input = None;
                        ui_state.selected_audio_output = None;
                        ui_state.mic_input_gain = DEFAULT_MIC_INPUT_GAIN;
                        ui_state.noise_suppression_enabled = true;
                        audio_device_watch_state.note_explicit_selection(AudioDeviceDirection::Input);
                        audio_device_watch_state.note_explicit_selection(AudioDeviceDirection::Output);
                        ui_state.voice_profile = from_voice_profile(prefs.voice_profile);
                        ui_state.voice_input_mode = from_voice_input_mode(prefs.voice_input_mode);
                        ui_state.last_vad_threshold_dbfs = -42.0;
                        ui_state.last_vad_holdover_ms = 250;
                        ui_state.last_vad_auto_sensitivity = true;
                        ui_state.ptt_config = UiPttConfig::default();
                        ui_state.soundboard_master_volume = prefs.soundboard_master_volume;
                        ui_state.cue_sounds_volume = prefs.cue_sounds_volume;
                        ui_state.cue_join_leave_enabled = prefs.cue_join_leave_enabled;
                        ui_state.cue_mute_deafen_enabled = prefs.cue_mute_deafen_enabled;
                        ui_state.cue_ringtone_enabled = prefs.cue_ringtone_enabled;
                        let _ = ringtone_settings_tx.send((
                            prefs.cue_sounds_volume,
                            prefs.cue_ringtone_enabled,
                        ));

                        soundboard_slot.set_master_volume(prefs.soundboard_master_volume);
                        if soundboard_slot.update_output_device(None).await {
                            spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                        }
                        if !unifies_ptt_in_global_hotkeys_session() {
                            stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                        } else {
                            let desired_specs = build_desired_global_hotkey_specs(
                                &prefs.keybindings,
                                prefs.voice_input_mode,
                                false,
                                &ui_state.ptt_config.preferred_trigger,
                                true,
                            );
                            let _ = sync_host_global_hotkeys_session(
                                desired_specs,
                                &mut last_global_hotkey_specs,
                                &mut ui_state.global_hotkeys_status,
                                &mut ui_state.ptt_config,
                                &mut global_hotkeys_session,
                                false,
                            )
                            .await;
                        }

                        if idle_mic_task.is_some() {
                            stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                            match start_idle_mic_test(
                                Arc::clone(&audio_selection),
                                Arc::clone(&idle_voice_gate),
                                Arc::clone(&idle_mic_loopback_enabled),
                                idle_meter_tx.clone(),
                                endpoints.evt_tx.clone(),
                            ).await {
                                Ok((stop_tx, task)) => {
                                    idle_mic_stop_tx = Some(stop_tx);
                                    idle_mic_task = Some(task);
                                }
                                Err(err) => {
                                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                        scope: "mic_test".to_owned(),
                                        message: err,
                                    });
                                }
                            }
                        }

                        rtc_bridge.send(RtcCommand::SetVoiceProfile(prefs.voice_profile));
                        rtc_bridge.send(RtcCommand::SetVoiceInputMode(prefs.voice_input_mode));
                        rtc_bridge.send(RtcCommand::SetSoundboardMasterVolume(prefs.soundboard_master_volume));
                        rtc_bridge.send(RtcCommand::SetAudioInputDevice(None));
                        rtc_bridge.send(RtcCommand::SetAudioOutputDevice(None));
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::RefreshCaptureTargets => {
                        refresh_targets(&selection, &mut ui_state).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::RefreshAudioApps => {
                        refresh_audio_apps(&selection, &mut ui_state).await;
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::StartScreenshare(cfg) => {
                        if needs_lazy_target_discovery(&selection) {
                            refresh_targets(&selection, &mut ui_state).await;
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                        clear_portal_restore_token(&selection);
                        clear_synthetic_capture(&selection);
                        lock_unpoisoned(&selection).quick_share_monitor_only = false;
                        apply_selection_from_config(&selection, &cfg);
                        let filter = to_screenshare_audio_filter(&cfg.audio_filter);
                        if prefs.screenshare_audio_filter != filter {
                            prefs.screenshare_audio_filter = filter.clone();
                            ui_state.screenshare_audio_filter =
                                from_screenshare_audio_filter(&filter);
                            if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                                tracing::warn!(%err, "Failed persisting screenshare_audio_filter");
                            }
                        }
                        rtc_bridge.send(RtcCommand::StartScreenshare(to_screenshare_config(&cfg)));
                    }
                    RtcViewCommand::StartSyntheticScreenshare {
                        config,
                        width,
                        height,
                        fps,
                    } => {
                        clear_portal_restore_token(&selection);
                        set_synthetic_capture(
                            &selection,
                            SyntheticCaptureConfig {
                                width,
                                height,
                                fps,
                                ..Default::default()
                            },
                        );
                        let mut screenshare_cfg = to_screenshare_config(&config);
                        screenshare_cfg.preserve_resolution = true;
                        rtc_bridge.send(RtcCommand::StartScreenshare(screenshare_cfg));
                    }
                    RtcViewCommand::UpdateScreenshare(cfg) => {
                        if needs_lazy_target_discovery(&selection) {
                            refresh_targets(&selection, &mut ui_state).await;
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                        clear_synthetic_capture(&selection);
                        lock_unpoisoned(&selection).quick_share_monitor_only = false;
                        let same_capture_target = lock_unpoisoned(&selection).capture_target_id
                            == cfg.selected_capture_target_id;
                        apply_selection_from_config(&selection, &cfg);
                        lock_unpoisoned(&selection).reuse_restore_token_once = same_capture_target;
                        let filter = to_screenshare_audio_filter(&cfg.audio_filter);
                        if prefs.screenshare_audio_filter != filter {
                            prefs.screenshare_audio_filter = filter.clone();
                            ui_state.screenshare_audio_filter =
                                from_screenshare_audio_filter(&filter);
                            if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                                tracing::warn!(%err, "Failed persisting screenshare_audio_filter");
                            }
                        }
                        rtc_bridge.send(RtcCommand::UpdateScreenshare(to_screenshare_config(&cfg)));
                    }
                    RtcViewCommand::StopScreenshare => {
                        tracing::info!("RTC host dispatching StopScreenshare");
                        clear_portal_restore_token(&selection);
                        clear_synthetic_capture(&selection);
                        abort_local_preview_forwarder(
                            &mut local_preview_forwarder,
                            Some(&endpoints.evt_tx),
                        );
                        rtc_bridge.send(RtcCommand::StopScreenshare);
                    }
                    RtcViewCommand::SetScreenshareAudioEnabled { enabled } => {
                        rtc_bridge.send(RtcCommand::SetScreenshareAudioEnabled { enabled });
                    }
                    RtcViewCommand::UpdateScreenshareAudioFilter(ui_filter) => {
                        let filter = to_screenshare_audio_filter(&ui_filter);
                        lock_unpoisoned(&selection).audio_filter = filter.clone();
                        let ui_sanitized = from_screenshare_audio_filter(&filter);
                        ui_state.screenshare_audio_filter = ui_sanitized;
                        if prefs.screenshare_audio_filter != filter {
                            prefs.screenshare_audio_filter = filter.clone();
                            if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                                tracing::warn!(%err, "Failed persisting screenshare_audio_filter");
                            }
                        }
                        rtc_bridge.send(RtcCommand::UpdateScreenshareAudioFilter(filter));
                        let _ = endpoints
                            .evt_tx
                            .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::UpdateDualShareLayout(layout) => {
                        rtc_bridge.send(RtcCommand::UpdateDualShareLayout(
                            bridge_convert::to_dual_share_layout(layout),
                        ));
                    }
                    RtcViewCommand::SwapDualShareSlots => {
                        rtc_bridge.send(RtcCommand::SwapDualShareSlots);
                    }
                    RtcViewCommand::SetDualShareSolo(focus_mode) => {
                        rtc_bridge.send(RtcCommand::SetDualShareSolo(
                            bridge_convert::to_dual_share_focus_mode(focus_mode),
                        ));
                    }
                    RtcViewCommand::ReplaceDualShareSlot {
                        slot,
                        target_id,
                        label,
                    } => {
                        rtc_bridge.send(RtcCommand::ReplaceDualShareSlot {
                            slot: bridge_convert::to_dual_share_slot(slot),
                            target_id,
                            label,
                        });
                    }
                    RtcViewCommand::SetLocalScreensharePreviewEnabled(enabled) => {
                        local_preview_enabled.store(enabled, Ordering::Release);
                        if !enabled {
                            if let Some((tx, _)) = local_preview_forwarder.as_ref() {
                                tx.clear_pending();
                            }
                        }
                        rtc_bridge.send(RtcCommand::SetLocalScreensharePreviewEnabled(enabled));
                    }
                    RtcViewCommand::SetTrayVideoPaused(paused) => {
                        rtc_bridge.send(RtcCommand::SetTrayVideoPaused(paused));
                    }
                    RtcViewCommand::TrimForTray => {
                        soundboard_lru.clear();
                        if ui_state.active_screenshare.is_none() {
                            clear_discovered_targets(&selection);
                        }
                        rtc_bridge.send(RtcCommand::TrimForTray);
                    }
                    RtcViewCommand::SetRemoteScreenshareWatching {
                        participant_id,
                        video_track_id,
                        subscribed,
                    } => {
                        rtc_bridge.send(RtcCommand::SetRemoteScreenshareWatching {
                            participant_id,
                            video_track_id,
                            subscribed,
                        });
                    }
                    RtcViewCommand::UpdateRemoteVideoViewport {
                        participant_id,
                        track_id,
                        visible,
                        width,
                        height,
                    } => {
                        rtc_bridge.send(RtcCommand::UpdateRemoteVideoViewport {
                            participant_id,
                            track_id,
                            visible,
                            width,
                            height,
                        });
                    }
                    RtcViewCommand::SetParticipantVoiceVolume { participant_id, volume } => {
                        handle_participant_stream_volume(
                            &participant_id,
                            AudioTrackRole::Voice,
                            volume,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantVoiceMuted { participant_id, muted } => {
                        handle_participant_stream_muted(
                            &participant_id,
                            AudioTrackRole::Voice,
                            muted,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantStreamVolume { participant_id, volume } => {
                        handle_participant_stream_volume(
                            &participant_id,
                            AudioTrackRole::ScreenShareAudio,
                            volume,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantStreamMuted { participant_id, muted } => {
                        handle_participant_stream_muted(
                            &participant_id,
                            AudioTrackRole::ScreenShareAudio,
                            muted,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantAudioGain { participant_id, stream, gain } => {
                        handle_participant_stream_volume(
                            &participant_id,
                            to_audio_track_role(stream),
                            gain,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::SetParticipantAudioMuted { participant_id, stream, muted } => {
                        handle_participant_stream_muted(
                            &participant_id,
                            to_audio_track_role(stream),
                            muted,
                            &ui_state,
                            &mut prefs,
                            &rtc_bridge,
                            &mut volume_prefs_dirty,
                            &mut volume_prefs_flush_deadline,
                        );
                    }
                    RtcViewCommand::ResetParticipantVolumes { participant_id } => {
                        let vol_key = resolve_host_volume_key(&ui_state, &participant_id);
                        if prefs.reset_participant_volumes(vol_key) {
                            volume_prefs_dirty = true;
                            volume_prefs_flush_deadline = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                            );
                        }
                        rtc_bridge.send(RtcCommand::ResetParticipantVolumes { participant_id });
                    }
                    RtcViewCommand::PlaySoundboardClip { url, shortcode } => {
                        rtc_bridge.send(RtcCommand::PlaySoundboardClip { url, shortcode });
                    }
                    RtcViewCommand::SetSoundboardMasterVolume(volume) => {
                        let clamped = validate_soundboard_volume(volume)
                            .unwrap_or(DEFAULT_SOUNDBOARD_MASTER_VOLUME);
                        prefs.soundboard_master_volume = clamped;
                        volume_prefs_dirty = true;
                        volume_prefs_flush_deadline = Some(
                            tokio::time::Instant::now()
                                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                        );
                        ui_state.soundboard_master_volume = clamped;
                        soundboard_slot.set_master_volume(clamped);
                        rtc_bridge.send(RtcCommand::SetSoundboardMasterVolume(clamped));
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::SetParticipantSoundboardMuted { user_id, muted } => {
                        if muted {
                            prefs.soundboard_muted_users.insert(user_id.clone());
                        } else {
                            prefs.soundboard_muted_users.remove(&user_id);
                        }
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting soundboard_muted_users");
                        }
                        ui_state.soundboard_muted_users = prefs.soundboard_muted_users.clone();
                        for p in ui_state.participants.values_mut() {
                            if p.user_id == user_id {
                                p.audio.soundboard_muted = muted;
                            }
                        }
                        if muted {
                            let mut keys = vec![sender_audio_key(&user_id, "")];
                            for (pid, p) in &ui_state.participants {
                                if p.user_id == user_id {
                                    keys.push(sender_audio_key(&user_id, pid));
                                }
                            }
                            soundboard_slot.mute_sender(&user_id, &keys);
                        }
                        rtc_bridge.send(RtcCommand::SetParticipantSoundboardMuted { user_id, muted });
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::StopAllSoundboard => {
                        soundboard_slot.stop_all();
                    }
                    RtcViewCommand::SaveGraphicsPreferences {
                        ui_gpu_id,
                        ui_gpu_device_id,
                        default_encoder,
                        mark_prompt_completed,
                    } => {
                        let resolved_gpu = ui_gpu_id
                            .as_deref()
                            .and_then(|id| hardware_caps.gpus.iter().find(|g| g.id == id));
                        prefs.selected_ui_gpu_id = ui_gpu_id;
                        prefs.selected_ui_gpu_device_id =
                            resolved_gpu.map(|g| g.device_id).or(ui_gpu_device_id);
                        prefs.selected_ui_gpu_class = resolved_gpu.map(|g| g.class);
                        if mark_prompt_completed {
                            prefs.gpu_prompt_completed = true;
                        }
                        prefs.default_encoder_backend = default_encoder.map(to_encoder_backend);
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                scope: "graphics_prefs".to_owned(),
                                message: err,
                            });
                        } else {
                            persist_os_gpu_preference_on_save(prefs.selected_ui_gpu_class);
                            ui_state.graphics_prefs = from_graphics_prefs(&prefs, active_startup_gpu_id.clone());
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                    }
                    RtcViewCommand::SaveQuickShareDefaults(next_qs) => {
                        let clean = next_qs.sanitized();
                        prefs.quick_share = clean.clone();
                        lock_unpoisoned(&selection).quick_share_restore_token =
                            clean.wayland_quick_share_restore_token.clone();
                        ui_state.quick_share = clean;
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                scope: "quick_share".to_owned(),
                                message: err,
                            });
                        } else {
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(
                                ui_state.clone(),
                            )));
                        }
                    }
                    RtcViewCommand::PickWaylandQuickShareDisplay => {
                        #[cfg(target_os = "linux")]
                        {
                            let tok_tx = quick_share_token_tx.clone();
                            let evt_tx = endpoints.evt_tx.clone();
                            tokio::spawn(async move {
                                match ratrix_media::linux::portal::pick_wayland_monitor_restore_token().await {
                                    Ok(Some(token)) => {
                                        let _ = tok_tx.send_async(Some(token)).await;
                                    }
                                    Ok(None) => {
                                        let _ = evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                            scope: "quick_share".to_owned(),
                                            message: "Compositor did not issue a persistent restore token; Quick-Share will open the monitor picker when triggered.".to_owned(),
                                        });
                                    }
                                    Err(ratrix_media::MediaError::Cancelled) => {}
                                    Err(err) => {
                                        let _ = evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                            scope: "quick_share".to_owned(),
                                            message: format!("Failed choosing Wayland default display: {err}"),
                                        });
                                    }
                                }
                            });
                        }
                    }
                    RtcViewCommand::ClearWaylandQuickShareToken => {
                        prefs.quick_share.wayland_quick_share_restore_token = None;
                        lock_unpoisoned(&selection).quick_share_restore_token = None;
                        ui_state.quick_share.wayland_quick_share_restore_token = None;
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed clearing wayland_quick_share_restore_token");
                        }
                        let _ = endpoints
                            .evt_tx
                            .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::DismissError => {
                        ui_state.last_error = None;
                        rtc_bridge.send(RtcCommand::DismissError);
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                    RtcViewCommand::Shutdown => {
                        if drain_watched_prefs(
                            &mut draft_watch_rx,
                            &mut tray_watch_rx,
                            &mut status_watch_rx,
                            &mut prefs,
                        ) {
                            volume_prefs_dirty = true;
                        }
                        if volume_prefs_dirty {
                            flush_volume_prefs_blocking(&store_dir, &prefs).await;
                        }
                        clear_synthetic_capture(&selection);
                        one_shot_cues.stop().await;
                        soundboard_slot.reset().await;
                        soundboard_lru.clear();
                        if let Some(mut watcher) = audio_device_watcher.take() {
                            watcher.stop();
                        }
                        stop_idle_mic_test(&mut idle_mic_stop_tx, &mut idle_mic_task, &endpoints.evt_tx).await;
                        stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                        stop_host_global_hotkeys(
                            &mut global_hotkeys_session,
                            &mut last_global_hotkey_specs,
                            &mut ui_state.global_hotkeys_status,
                            &mut ui_state.ptt_config,
                        )
                        .await;
                        abort_all_video_forwarders(&mut video_forwarders);
                        abort_local_preview_forwarder(&mut local_preview_forwarder, None);
                        rtc_bridge.send(RtcCommand::Shutdown);
                        break;
                    }
                }
            }
            rtc_ev_res = rtc_bridge.evt_rx.recv_async() => {
                let Ok(rtc_ev) = rtc_ev_res else {
                    break;
                };
                match rtc_ev {
                    RtcEvent::StateChanged(core_state) => {
                        let was_active = ui_state.connection.is_active();
                        let was_connected =
                            matches!(ui_state.connection, UiCallConnectionState::Connected);
                        let was_mic_muted = ui_state.mic_muted;
                        let was_deafened = ui_state.deafened;
                        let was_ptt_pressed = ui_state.ptt_pressed;
                        merge_core_rtc_state(
                            &mut ui_state,
                            &core_state,
                            &hardware_caps,
                            &prefs,
                            &active_startup_gpu_id,
                        );
                        matrix_backend.set_local_call_room(if ui_state.connection.is_active() {
                            ui_state.active_room_id.clone()
                        } else {
                            None
                        });
                        let is_connected =
                            matches!(ui_state.connection, UiCallConnectionState::Connected);
                        let cue_settings = cue_settings_from_prefs(&prefs);
                        if is_connected && !was_connected {
                            if !unifies_ptt_in_global_hotkeys_session() {
                                sync_host_ptt_session(
                                    prefs.voice_input_mode,
                                    true,
                                    &mut ui_state.ptt_config,
                                    &mut ptt_session,
                                )
                                .await;
                            } else {
                                let desired_specs = build_desired_global_hotkey_specs(
                                    &prefs.keybindings,
                                    prefs.voice_input_mode,
                                    true,
                                    &ui_state.ptt_config.preferred_trigger,
                                    true,
                                );
                                let _ = sync_host_global_hotkeys_session(
                                    desired_specs,
                                    &mut last_global_hotkey_specs,
                                    &mut ui_state.global_hotkeys_status,
                                    &mut ui_state.ptt_config,
                                    &mut global_hotkeys_session,
                                    false,
                                )
                                .await;
                            }
                            if let Some(decision) = cue_tracker.on_local_connected(
                                Instant::now(),
                                ui_state.deafened,
                                &cue_settings,
                            ) {
                                play_in_call_cue(decision, audio_device.as_ref());
                            }
                        } else if is_connected && was_connected {
                            if let Some(decision) = resolve_in_call_state_change_cue(
                                was_deafened,
                                was_mic_muted,
                                was_ptt_pressed,
                                &ui_state,
                                &cue_settings,
                            ) {
                                play_in_call_cue(decision, audio_device.as_ref());
                            }
                        }

                        // SoundboardPlaybackHandle stays unopened until the first explicit soundboard clip plays.
                        // Keep latest deafened/volume state synced even while Unopened.
                        soundboard_slot.set_deafened(ui_state.deafened);
                        soundboard_slot.set_master_volume(ui_state.soundboard_master_volume);
                        if (was_connected && !is_connected) || !ui_state.connection.is_active() {
                            let leave_cue = if was_connected && !is_connected {
                                cue_tracker.on_local_disconnected(ui_state.deafened, &cue_settings)
                            } else {
                                None
                            };
                            soundboard_slot.reset().await;
                            if let Some(decision) = leave_cue {
                                one_shot_cues
                                    .enqueue(vec![decision.cue.as_decoded_clip()], decision.gain)
                                    .await;
                            }
                        }

                        cleanup_capture_selection_on_state_transition(
                            was_active,
                            ui_state.connection.is_active(),
                            ui_state.active_screenshare.is_none(),
                            &selection,
                        );
                        if was_active && !ui_state.connection.is_active() {
                            idle_mic_loopback_enabled.store(false, Ordering::Release);
                            ui_state.mic_test_loopback = false;
                            ui_state.local_testing_mic = false;
                            soundboard_lru.clear();
                            abort_all_video_forwarders(&mut video_forwarders);
                            abort_local_preview_forwarder(
                                &mut local_preview_forwarder,
                                Some(&endpoints.evt_tx),
                            );
                            if idle_mic_task.is_none() {
                                if !unifies_ptt_in_global_hotkeys_session() {
                                    stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                                } else {
                                    let desired_specs = build_desired_global_hotkey_specs(
                                        &prefs.keybindings,
                                        prefs.voice_input_mode,
                                        false,
                                        &ui_state.ptt_config.preferred_trigger,
                                        true,
                                    );
                                    let _ = sync_host_global_hotkeys_session(
                                        desired_specs,
                                        &mut last_global_hotkey_specs,
                                        &mut ui_state.global_hotkeys_status,
                                        &mut ui_state.ptt_config,
                                        &mut global_hotkeys_session,
                                        false,
                                    )
                                    .await;
                                }
                            }
                        } else if ui_state.active_screenshare.is_none()
                            && local_preview_forwarder.is_some()
                        {
                            abort_local_preview_forwarder(
                                &mut local_preview_forwarder,
                                Some(&endpoints.evt_tx),
                            );
                        }
                        let _ = endpoints.evt_tx.send_async(RtcViewEvent::StateChanged(Arc::new(ui_state.clone()))).await;
                    }
                    RtcEvent::TelemetryTick(t) => {
                        let ui_t = from_call_telemetry(&t);
                        ui_state.telemetry = ui_t.clone();
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::TelemetryTick(ui_t));
                    }
                    RtcEvent::MicLevelUpdated { level, gate_open } => {
                        last_call_mic_meter = UiMicMeter {
                            rms_dbfs: level.rms_dbfs,
                            peak_dbfs: level.peak_dbfs,
                            gate_open,
                            testing_idle_mic: false,
                        };
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::MicLevelUpdated(last_call_mic_meter));
                    }
                    RtcEvent::RemoteVideoTrackAttached {
                        participant_id,
                        track_id,
                        frames,
                    } => {
                        let key = (participant_id.clone(), track_id.clone());
                        if let Some((old_tx, old_task)) = video_forwarders.remove(&key) {
                            stop_video_forwarder(old_tx, old_task);
                        }
                        let (ui_tx, ui_rx) = create_ui_video_slot();
                        let fwd_tx = ui_tx.clone();
                        let log_pid = participant_id.clone();
                        let log_tid = track_id.clone();
                        let fwd_task = tokio::spawn(async move {
                            let mut dropped_invalid: u64 = 0;
                            while let Some(raw) = frames.recv().await {
                                let latest = match frames.recv_latest() {
                                    Ok(newer) => newer,
                                    Err(_) => raw,
                                };
                                if let Some(ui_frame) = convert_raw_video_frame(latest) {
                                    if fwd_tx.send_latest(ui_frame).is_err() {
                                        break;
                                    }
                                } else {
                                    dropped_invalid = dropped_invalid.saturating_add(1);
                                    if dropped_invalid == 1 || dropped_invalid.is_multiple_of(60) {
                                        tracing::debug!(
                                            participant_id = %log_pid,
                                            track_id = %log_tid,
                                            dropped_invalid,
                                            "Dropped remote video frame during UI bridge conversion"
                                        );
                                    }
                                }
                            }
                            fwd_tx.close();
                        });
                        video_forwarders.insert(key, (ui_tx, fwd_task));
                        let _ = endpoints.evt_tx.send_async(RtcViewEvent::RemoteVideoTrackAttached {
                            participant_id,
                            track_id,
                            frames: ui_rx,
                        }).await;
                    }
                    RtcEvent::RemoteVideoTrackDetached {
                        participant_id,
                        track_id,
                    } => {
                        let key = (participant_id.clone(), track_id.clone());
                        if let Some((old_tx, old_task)) = video_forwarders.remove(&key) {
                            stop_video_forwarder(old_tx, old_task);
                        }
                        let _ = endpoints.evt_tx.send_async(RtcViewEvent::RemoteVideoTrackDetached {
                            participant_id,
                            track_id,
                        }).await;
                    }
                    RtcEvent::LocalScreensharePreviewAttached { frames } => {
                        abort_local_preview_forwarder(&mut local_preview_forwarder, None);
                        let (ui_tx, ui_rx) = create_ui_video_slot();
                        let fwd_tx = ui_tx.clone();
                        let gate = Arc::clone(&local_preview_enabled);
                        let preview_pool = LocalPreviewBufferPool::new();
                        let fwd_task = tokio::spawn(async move {
                            while let Some(raw) = frames.recv().await {
                                if !gate.load(Ordering::Acquire) {
                                    continue;
                                }
                                let latest = match frames.recv_latest() {
                                    Ok(newer) => newer,
                                    Err(_) => raw,
                                };
                                if let Some(ui_frame) =
                                    convert_local_preview_frame_shared_with_pool(
                                        &latest,
                                        Some(&preview_pool),
                                    )
                                {
                                    if fwd_tx.send_latest(ui_frame).is_err() {
                                        break;
                                    }
                                }
                            }
                            fwd_tx.close();
                        });
                        local_preview_forwarder = Some((ui_tx, fwd_task));
                        let _ = endpoints
                            .evt_tx
                            .send_async(RtcViewEvent::LocalScreensharePreviewAttached {
                                frames: ui_rx,
                            })
                            .await;
                    }
                    RtcEvent::LocalScreensharePreviewDetached => {
                        clear_portal_restore_token(&selection);
                        abort_local_preview_forwarder(&mut local_preview_forwarder, None);
                        let _ = endpoints
                            .evt_tx
                            .send_async(RtcViewEvent::LocalScreensharePreviewDetached)
                            .await;
                    }
                    RtcEvent::SoundboardPlayReceived {
                        sender_participant_id,
                        sender_user_id,
                        url,
                        shortcode,
                        is_local,
                    } => {
                        if !matches!(ui_state.connection, UiCallConnectionState::Connected) {
                            continue;
                        }
                        if !is_local && ui_state.soundboard_muted_users.contains(&sender_user_id) {
                            continue;
                        }
                        if let Some(mut dead) = soundboard_slot.reset_if_dead() {
                            tokio::spawn(async move {
                                dead.stop_async().await;
                            });
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                scope: "soundboard_audio".to_owned(),
                                message: "Soundboard audio output disconnected; reopening on available device.".to_owned(),
                            });
                        }
                        if soundboard_slot.needs_open() {
                            spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                        }
                        if let Some(clip) = soundboard_lru.get(&url) {
                            soundboard_slot.enqueue_or_play(
                                DecodedPlayJob {
                                    url,
                                    shortcode,
                                    sender_participant_id,
                                    sender_user_id,
                                    is_local,
                                    clip,
                                },
                                &endpoints.evt_tx,
                            );
                        } else if let Ok(permit) = Arc::clone(&fetch_semaphore).try_acquire_owned() {
                            let cache = Arc::clone(&media_cache);
                            let backend = Arc::clone(&matrix_backend);
                            let decoded_tx = decoded_tx.clone();
                            let sb_evt_tx = endpoints.evt_tx.clone();
                            tokio::spawn(async move {
                                let _permit = permit;
                                let url_for_fetch = url.clone();
                                match cache
                                    .get_or_fetch_public(&url, || async move {
                                        backend
                                            .download_public_media_capped(
                                                &url_for_fetch,
                                                ratrix_core::MAX_SOUNDBOARD_UPLOAD_BYTES,
                                            )
                                            .await
                                    })
                                    .await
                                {
                                    Ok((blob, _stats)) => {
                                        let data = blob.data;
                                        let mime = blob.mime_type;
                                        let sc_log = shortcode.clone();
                                        match tokio::task::spawn_blocking(move || {
                                            decode_soundboard_audio(&data, Some(mime.as_str()))
                                        })
                                        .await
                                        {
                                            Ok(Ok(clip)) => {
                                                let _ = decoded_tx
                                                    .send(DecodedPlayJob {
                                                        url,
                                                        shortcode,
                                                        sender_participant_id,
                                                        sender_user_id,
                                                        is_local,
                                                        clip: Arc::new(clip),
                                                    })
                                                    .await;
                                            }
                                            Ok(Err(err)) => {
                                                tracing::warn!(
                                                    shortcode = %sc_log,
                                                    %err,
                                                    "Failed decoding soundboard clip"
                                                );
                                                let _ = sb_evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                                    scope: "soundboard_audio".to_owned(),
                                                    message: format!("Soundboard clip ':{sc_log}:' failed to decode: {err}"),
                                                });
                                            }
                                            Err(err) => {
                                                tracing::warn!(
                                                    shortcode = %sc_log,
                                                    %err,
                                                    "Soundboard decode task panicked"
                                                );
                                                let _ = sb_evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                                    scope: "soundboard_audio".to_owned(),
                                                    message: format!("Soundboard clip ':{sc_log}:' decode worker failed."),
                                                });
                                            }
                                        }
                                    }
                                    Err(err) => {
                                        tracing::warn!(%url, %err, "Failed fetching public soundboard clip");
                                        let _ = sb_evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                            scope: "soundboard_audio".to_owned(),
                                            message: format!("Failed fetching soundboard clip ':{shortcode}:': {err}"),
                                        });
                                    }
                                }
                            });
                        } else {
                            tracing::debug!(%shortcode, "Dropped soundboard fetch (concurrency limit reached)");
                        }
                    }
                    RtcEvent::SoundboardPacketRejected {
                        sender_participant_id,
                        reason,
                    } => {
                        tracing::warn!(
                            sender = ?sender_participant_id,
                            %reason,
                            "Rejected incoming soundboard packet"
                        );
                    }
                    RtcEvent::ParticipantJoined { participant_id: _ } => {
                        if matches!(ui_state.connection, UiCallConnectionState::Connected) {
                            if let Some(decision) = cue_tracker.on_remote_participant_joined(
                                Instant::now(),
                                ui_state.deafened,
                                &cue_settings_from_prefs(&prefs),
                            ) {
                                play_in_call_cue(decision, audio_device.as_ref());
                            }
                        }
                    }
                    RtcEvent::ParticipantLeft { participant_id: _ } => {
                        if matches!(ui_state.connection, UiCallConnectionState::Connected) {
                            if let Some(decision) = cue_tracker.on_remote_participant_left(
                                ui_state.deafened,
                                &cue_settings_from_prefs(&prefs),
                            ) {
                                play_in_call_cue(decision, audio_device.as_ref());
                            }
                        }
                    }
                    RtcEvent::CallNotice { room_id, message } => {
                        ui_state.call_notice = Some(message.clone());
                        let _ = endpoints
                            .evt_tx
                            .try_send(RtcViewEvent::CallNotice { room_id, message });
                    }
                    RtcEvent::ErrorOccurred { scope, message } => {
                        ui_state.last_error = Some(message.clone());
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred { scope, message });
                    }
                }
            }
            Some((open_gen, open_res)) = sb_open_rx.recv() => {
                let connected = matches!(ui_state.connection, UiCallConnectionState::Connected);
                if let Some(mut stale) = soundboard_slot.on_open_completed(
                    open_gen,
                    open_res,
                    connected,
                    &ui_state.soundboard_muted_users,
                    &endpoints.evt_tx,
                ) {
                    tokio::spawn(async move {
                        stale.stop_async().await;
                    });
                }
            }
            Some(job) = decoded_rx.recv() => {
                let clip_ref = Arc::clone(&job.clip);
                soundboard_lru.insert(job.url.clone(), clip_ref);
                if matches!(ui_state.connection, UiCallConnectionState::Connected)
                    && (job.is_local || !ui_state.soundboard_muted_users.contains(&job.sender_user_id))
                {
                    if let Some(mut dead) = soundboard_slot.reset_if_dead() {
                        tokio::spawn(async move {
                            dead.stop_async().await;
                        });
                        let _ = endpoints.evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                            scope: "soundboard_audio".to_owned(),
                            message: "Soundboard audio output disconnected; reopening on available device.".to_owned(),
                        });
                    }
                    if soundboard_slot.needs_open() {
                        spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                    }
                    soundboard_slot.enqueue_or_play(job, &endpoints.evt_tx);
                }
            }
            ptt_ev = recv_opt_flume(ptt_session.as_ref().map(|p| p.events())) => {
                if let Some(ev) = ptt_ev {
                    match ev {
                        PttEvent::Pressed { .. } => {
                            lock_unpoisoned(&idle_voice_gate).set_ptt_pressed(true, now_ms());
                            rtc_bridge.send(RtcCommand::SetPttPressed(true));
                        }
                        PttEvent::Released { .. } => {
                            lock_unpoisoned(&idle_voice_gate).set_ptt_pressed(false, now_ms());
                            rtc_bridge.send(RtcCommand::SetPttPressed(false));
                        }
                        PttEvent::BindingChanged { trigger_description, .. } => {
                            ui_state.ptt_config.bound_trigger = Some(trigger_description);
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                    }
                }
            }
            hotkey_ev = recv_opt_flume(global_hotkeys_session.as_ref().map(|s| s.events())) => {
                if let Some(ev) = hotkey_ev {
                    match ev {
                        GlobalHotkeyEvent::Activated { shortcut_id, .. } => {
                            if let Some(action) = KeybindAction::from_global_shortcut_id(&shortcut_id) {
                                match action {
                                    KeybindAction::PushToTalk => {
                                        lock_unpoisoned(&idle_voice_gate).set_ptt_pressed(true, now_ms());
                                        rtc_bridge.send(RtcCommand::SetPttPressed(true));
                                    }
                                    KeybindAction::ToggleMute
                                    | KeybindAction::ToggleDeafen
                                    | KeybindAction::DisconnectCall
                                    | KeybindAction::ToggleScreenshare
                                        if hotkey_dedup.should_accept(action, HotkeyTriggerSource::Global) =>
                                    {
                                        match action {
                                            KeybindAction::ToggleMute if ui_state.connection.is_active() => {
                                                rtc_bridge.send(RtcCommand::SetMicMuted(!ui_state.mic_muted));
                                            }
                                            KeybindAction::ToggleDeafen if ui_state.connection.is_active() => {
                                                let next = !ui_state.deafened;
                                                soundboard_slot.set_deafened(next);
                                                rtc_bridge.send(RtcCommand::SetDeafened(next));
                                            }
                                            KeybindAction::DisconnectCall if ui_state.connection.is_active() => {
                                                if volume_prefs_dirty {
                                                    flush_volume_prefs_blocking(&store_dir, &prefs).await;
                                                    volume_prefs_dirty = false;
                                                    volume_prefs_flush_deadline = None;
                                                }
                                                let leave_cue = cue_tracker.on_local_disconnected(
                                                    ui_state.deafened,
                                                    &cue_settings_from_prefs(&prefs),
                                                );
                                                clear_portal_restore_token(&selection);
                                                clear_synthetic_capture(&selection);
                                                clear_discovered_targets(&selection);
                                                soundboard_slot.reset().await;
                                                soundboard_lru.clear();
                                                if let Some(decision) = leave_cue {
                                                    one_shot_cues
                                                        .enqueue(vec![decision.cue.as_decoded_clip()], decision.gain)
                                                        .await;
                                                }
                                                abort_all_video_forwarders(&mut video_forwarders);
                                                abort_local_preview_forwarder(
                                                    &mut local_preview_forwarder,
                                                    Some(&endpoints.evt_tx),
                                                );
                                                rtc_bridge.send(RtcCommand::LeaveCall);
                                                if !last_call_mic_meter.testing_idle_mic {
                                                    if !unifies_ptt_in_global_hotkeys_session() {
                                                        stop_host_ptt(&mut ptt_session, &mut ui_state.ptt_config).await;
                                                    } else {
                                                        let desired_specs = build_desired_global_hotkey_specs(
                                                            &prefs.keybindings,
                                                            prefs.voice_input_mode,
                                                            idle_mic_task.is_some(),
                                                            &ui_state.ptt_config.preferred_trigger,
                                                            true,
                                                        );
                                                        let _ = sync_host_global_hotkeys_session(
                                                            desired_specs,
                                                            &mut last_global_hotkey_specs,
                                                            &mut ui_state.global_hotkeys_status,
                                                            &mut ui_state.ptt_config,
                                                            &mut global_hotkeys_session,
                                                            false,
                                                        )
                                                        .await;
                                                    }
                                                }
                                            }
                                            KeybindAction::ToggleScreenshare
                                                if ui_state.connection.is_active() =>
                                            {
                                                if ui_state.active_screenshare.is_none() {
                                                    ensure_runtime_encoders_reconciled(
                                                        &mut runtime_encoders,
                                                        RuntimeEncoderReconcileCtx {
                                                            hardware_caps: &mut hardware_caps,
                                                            prefs: &mut prefs,
                                                            ui_state: &mut ui_state,
                                                            store_dir: &store_dir,
                                                            active_startup_gpu_id:
                                                                &active_startup_gpu_id,
                                                            rtc_bridge: &rtc_bridge,
                                                            evt_tx: &endpoints.evt_tx,
                                                        },
                                                    )
                                                    .await;
                                                    if needs_lazy_target_discovery(&selection) {
                                                        refresh_targets(&selection, &mut ui_state)
                                                            .await;
                                                        let _ = endpoints.evt_tx.try_send(
                                                            RtcViewEvent::StateChanged(Arc::new(
                                                                ui_state.clone(),
                                                            )),
                                                        );
                                                    }
                                                }
                                                match resolve_toggle_screenshare_decision(
                                                    ui_state.connection.is_active(),
                                                    ui_state.active_screenshare.is_some(),
                                                    &prefs.quick_share,
                                                    &ui_state.hardware,
                                                    &ui_state.capture_targets,
                                                ) {
                                                    Some(QuickShareToggleDecision::Stop) => {
                                                        clear_portal_restore_token(&selection);
                                                        clear_synthetic_capture(&selection);
                                                        abort_local_preview_forwarder(
                                                            &mut local_preview_forwarder,
                                                            Some(&endpoints.evt_tx),
                                                        );
                                                        rtc_bridge
                                                            .send(RtcCommand::StopScreenshare);
                                                    }
                                                    Some(QuickShareToggleDecision::Start(
                                                        ui_cfg,
                                                    )) => {
                                                        dispatch_quick_share_start(
                                                            ui_cfg,
                                                            &prefs,
                                                            &selection,
                                                            &rtc_bridge,
                                                        );
                                                    }
                                                    None => {}
                                                }
                                            }
                                            _ => {}
                                        }
                                        let _ = endpoints.evt_tx.try_send(
                                            RtcViewEvent::GlobalHotkeyTriggered { action },
                                        );
                                    }
                                    _ => {}
                                }
                            }
                        }
                        GlobalHotkeyEvent::Deactivated { shortcut_id, .. } => {
                            if KeybindAction::from_global_shortcut_id(&shortcut_id)
                                == Some(KeybindAction::PushToTalk)
                            {
                                lock_unpoisoned(&idle_voice_gate).set_ptt_pressed(false, now_ms());
                                rtc_bridge.send(RtcCommand::SetPttPressed(false));
                            }
                        }
                        GlobalHotkeyEvent::BindingsChanged { bound_triggers } => {
                            let mapped: BTreeMap<KeybindAction, String> = bound_triggers
                                .iter()
                                .filter_map(|(id, trig)| {
                                    KeybindAction::from_global_shortcut_id(id)
                                        .map(|a| (a, trig.clone()))
                                })
                                .collect();
                            if let Some(ptt_trig) = mapped.get(&KeybindAction::PushToTalk) {
                                ui_state.ptt_config.bound_trigger = Some(ptt_trig.clone());
                            }
                            if let GlobalHotkeysStatus::PortalConfigured {
                                bound_triggers: ref mut existing,
                                ..
                            } = ui_state.global_hotkeys_status
                            {
                                *existing = mapped;
                            }
                            let _ = endpoints
                                .evt_tx
                                .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                        GlobalHotkeyEvent::StatusChanged(backend_status) => {
                            let next_status = from_global_hotkey_backend_status(&backend_status);
                            ui_state.global_hotkeys_status = next_status;
                            if unifies_ptt_in_global_hotkeys_session() {
                                let ptt_reg = last_global_hotkey_specs
                                    .iter()
                                    .any(|s| s.id == "ratrix-ptt");
                                sync_ptt_config_from_global_status(
                                    &ui_state.global_hotkeys_status,
                                    ptt_reg,
                                    &mut ui_state.ptt_config,
                                );
                            }
                            let _ = endpoints
                                .evt_tx
                                .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                        }
                    }
                }
            }
            watch_ev = recv_opt_flume(audio_device_watch_rx.as_ref()) => {
                if let Some(ev) = watch_ev {
                    refresh_audio_devices(&mut hardware_caps, &mut ui_state).await;
                    let actions = audio_device_watch_state.evaluate_with_routing(
                        &ev,
                        prefs.selected_audio_input.as_deref(),
                        prefs.selected_audio_output.as_deref(),
                        &hardware_caps.audio_inputs,
                        &hardware_caps.audio_outputs,
                        ratrix_rtc::is_native_pipewire_audio_active(),
                    );
                    for action in actions {
                        match action.direction {
                            AudioDeviceDirection::Input => {
                                if let Some(rebind) = action.rebind_to {
                                    let target = rebind.clone();
                                    lock_unpoisoned(&audio_selection).input_device = target.clone();
                                    if action.persist_rebind {
                                        prefs.selected_audio_input = target.clone();
                                        ui_state.selected_audio_input = target.clone();
                                        let _ = save_rtc_prefs(&store_dir, &prefs);
                                    }
                                    rtc_bridge.send(RtcCommand::SetAudioInputDevice(target));
                                }
                            }
                            AudioDeviceDirection::Output => {
                                if let Some(rebind) = action.rebind_to {
                                    let target = rebind.clone();
                                    lock_unpoisoned(&audio_selection).output_device = target.clone();
                                    if action.persist_rebind {
                                        prefs.selected_audio_output = target.clone();
                                        ui_state.selected_audio_output = target.clone();
                                        let _ = save_rtc_prefs(&store_dir, &prefs);
                                    }
                                    rtc_bridge.send(RtcCommand::SetAudioOutputDevice(target.clone()));
                                    if soundboard_slot.update_output_device(target).await {
                                        spawn_soundboard_open(&mut soundboard_slot, &sb_open_tx);
                                    }
                                }
                            }
                        }
                        if let Some(notice) = action.notice {
                            let _ = endpoints.evt_tx.try_send(RtcViewEvent::AudioDeviceNotice(notice));
                        }
                    }
                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                }
            }
            mod_res = call_mod_rx.recv_async(), if !call_mod_rx_closed => {
                match mod_res {
                    Ok(LocalCallModerationUpdate::MembershipRevoked {
                        room_id,
                        banned,
                        reason,
                    }) => {
                        cached_room_power_levels.remove(&room_id);
                        rtc_bridge.send(RtcCommand::EnforceRoomModeration(
                            RtcRoomModerationEvent::MembershipRevoked {
                                room_id,
                                banned,
                                reason,
                            },
                        ));
                    }
                    Ok(LocalCallModerationUpdate::CallMembershipRedacted {
                        room_id,
                        moderator_id,
                        reason,
                    }) => {
                        rtc_bridge.send(RtcCommand::EnforceRoomModeration(
                            RtcRoomModerationEvent::CallMembershipRedacted {
                                room_id,
                                moderator_id,
                                reason,
                            },
                        ));
                    }
                    Ok(LocalCallModerationUpdate::PowerLevelsUpdated {
                        room_id,
                        local_power_level,
                        events_default,
                        call_member_level,
                    }) => {
                        cached_room_power_levels.insert(
                            room_id.clone(),
                            (local_power_level, events_default, call_member_level),
                        );
                        rtc_bridge.send(RtcCommand::EnforceRoomModeration(
                            RtcRoomModerationEvent::PowerLevelsUpdated {
                                room_id,
                                local_power_level,
                                events_default,
                                call_member_level,
                            },
                        ));
                    }
                    Err(_) => {
                        call_mod_rx_closed = true;
                    }
                }
            }
            tok_res = quick_share_token_rx.recv_async() => {
                if let Ok(token) = tok_res {
                    let clean_tok = token
                        .as_deref()
                        .map(str::trim)
                        .filter(|t| !t.is_empty())
                        .map(str::to_owned);
                    if prefs.quick_share.wayland_quick_share_restore_token != clean_tok {
                        prefs.quick_share.wayland_quick_share_restore_token = clean_tok.clone();
                        lock_unpoisoned(&selection).quick_share_restore_token = clean_tok;
                        ui_state.quick_share = prefs.quick_share.sanitized();
                        if let Err(err) = save_rtc_prefs(&store_dir, &prefs) {
                            tracing::warn!(%err, "Failed persisting wayland_quick_share_restore_token");
                        }
                        let _ = endpoints
                            .evt_tx
                            .try_send(RtcViewEvent::StateChanged(Arc::new(ui_state.clone())));
                    }
                }
            }
            meter_res = idle_meter_rx.recv_async() => {
                if let Ok(meter) = meter_res {
                    let _ = endpoints.evt_tx.try_send(RtcViewEvent::MicLevelUpdated(meter));
                }
            }
            _ = wait_opt_deadline(volume_prefs_flush_deadline) => {
                volume_prefs_flush_deadline = None;
                if volume_prefs_dirty {
                    flush_volume_prefs_blocking(&store_dir, &prefs).await;
                    volume_prefs_dirty = false;
                }
            }
            changed_res = draft_watch_rx.changed(), if !draft_watch_closed => {
                match changed_res {
                    Ok(()) => {
                        if drain_watched_prefs(
                            &mut draft_watch_rx,
                            &mut tray_watch_rx,
                            &mut status_watch_rx,
                            &mut prefs,
                        ) {
                            volume_prefs_dirty = true;
                            volume_prefs_flush_deadline = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                            );
                        }
                    }
                    Err(_) => {
                        draft_watch_closed = true;
                    }
                }
            }
            changed_res = tray_watch_rx.changed(), if !tray_watch_closed => {
                match changed_res {
                    Ok(()) => {
                        if drain_watched_prefs(
                            &mut draft_watch_rx,
                            &mut tray_watch_rx,
                            &mut status_watch_rx,
                            &mut prefs,
                        ) {
                            volume_prefs_dirty = true;
                            volume_prefs_flush_deadline = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                            );
                        }
                    }
                    Err(_) => {
                        tray_watch_closed = true;
                    }
                }
            }
            changed_res = status_watch_rx.changed(), if !status_watch_closed => {
                match changed_res {
                    Ok(()) => {
                        if drain_watched_prefs(
                            &mut draft_watch_rx,
                            &mut tray_watch_rx,
                            &mut status_watch_rx,
                            &mut prefs,
                        ) {
                            volume_prefs_dirty = true;
                            volume_prefs_flush_deadline = Some(
                                tokio::time::Instant::now()
                                    + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
                            );
                        }
                    }
                    Err(_) => {
                        status_watch_closed = true;
                    }
                }
            }
        }
    }

    let _ = actor_task.await;
}

/// Decision produced by `Toggle Screenshare` keybind (in-app or global) while in a call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum QuickShareToggleDecision {
    Stop,
    Start(ratrix_ui::UiScreenshareConfig),
}

/// Pure decision helper mapping `(in_call, is_sharing, quick_share_defaults, hardware, targets)`
/// to either `Stop` or an entire-screen `Start(UiScreenshareConfig)` (or `None` when not in a call).
pub(crate) fn resolve_toggle_screenshare_decision(
    in_call: bool,
    is_sharing: bool,
    quick_share: &ratrix_ui::QuickShareDefaults,
    hardware: &ratrix_ui::UiHardwareCapabilities,
    targets: &[ratrix_ui::UiCaptureTarget],
) -> Option<QuickShareToggleDecision> {
    if !in_call {
        return None;
    }
    if is_sharing {
        Some(QuickShareToggleDecision::Stop)
    } else {
        Some(QuickShareToggleDecision::Start(
            quick_share.build_screenshare_config(hardware, targets),
        ))
    }
}

/// Dispatches an immediate entire-screen `StartScreenshare` using persisted `QuickShareDefaults`.
fn dispatch_quick_share_start(
    ui_cfg: ratrix_ui::UiScreenshareConfig,
    prefs: &PersistedRtcPrefs,
    selection: &Arc<StdMutex<CaptureSelectionState>>,
    rtc_bridge: &RtcUiBridge,
) {
    clear_portal_restore_token(selection);
    clear_synthetic_capture(selection);
    apply_selection_from_config(selection, &ui_cfg);
    {
        let mut guard = lock_unpoisoned(selection);
        guard.quick_share_monitor_only = true;
        guard.quick_share_restore_token =
            prefs.quick_share.wayland_quick_share_restore_token.clone();
    }
    tracing::info!(
        resolution = ui_cfg.resolution.label(),
        fps = ui_cfg.fps.as_u32(),
        bitrate_kbps = ui_cfg.max_bitrate_bps / 1_000,
        include_system_audio = ui_cfg.include_system_audio,
        monitor_id = ?ui_cfg.selected_capture_target_id,
        has_wayland_token = prefs.quick_share.wayland_quick_share_restore_token.is_some(),
        "Starting direct Quick-Share entire-screen capture"
    );
    rtc_bridge.send(RtcCommand::StartScreenshare(to_screenshare_config(&ui_cfg)));
}

#[inline]
const fn to_audio_track_role(stream: UiAudioStreamKind) -> AudioTrackRole {
    match stream {
        UiAudioStreamKind::Voice => AudioTrackRole::Voice,
        UiAudioStreamKind::ScreenshareAudio => AudioTrackRole::ScreenShareAudio,
    }
}

fn resolve_host_volume_key<'a>(ui_state: &'a UiRtcState, participant_id: &'a str) -> &'a str {
    ui_state
        .participants
        .get(participant_id)
        .map(|p| p.user_id.trim())
        .filter(|u| !u.is_empty())
        .unwrap_or(participant_id)
}

#[allow(clippy::too_many_arguments)]
fn handle_participant_stream_volume(
    participant_id: &str,
    stream: AudioTrackRole,
    gain: f32,
    ui_state: &UiRtcState,
    prefs: &mut PersistedRtcPrefs,
    rtc_bridge: &RtcUiBridge,
    volume_prefs_dirty: &mut bool,
    volume_prefs_flush_deadline: &mut Option<tokio::time::Instant>,
) {
    let vol_key = resolve_host_volume_key(ui_state, participant_id);
    if prefs.update_participant_stream_volume(vol_key, stream, gain) {
        *volume_prefs_dirty = true;
        *volume_prefs_flush_deadline = Some(
            tokio::time::Instant::now()
                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
        );
    }
    rtc_bridge.send(RtcCommand::SetParticipantStreamVolume {
        participant_id: participant_id.to_owned(),
        stream,
        gain,
    });
}

#[allow(clippy::too_many_arguments)]
fn handle_participant_stream_muted(
    participant_id: &str,
    stream: AudioTrackRole,
    muted: bool,
    ui_state: &UiRtcState,
    prefs: &mut PersistedRtcPrefs,
    rtc_bridge: &RtcUiBridge,
    volume_prefs_dirty: &mut bool,
    volume_prefs_flush_deadline: &mut Option<tokio::time::Instant>,
) {
    let vol_key = resolve_host_volume_key(ui_state, participant_id);
    if prefs.update_participant_stream_muted(vol_key, stream, muted) {
        *volume_prefs_dirty = true;
        *volume_prefs_flush_deadline = Some(
            tokio::time::Instant::now()
                + std::time::Duration::from_millis(VOLUME_PREFS_DEBOUNCE_MS),
        );
    }
    rtc_bridge.send(RtcCommand::SetParticipantStreamMuted {
        participant_id: participant_id.to_owned(),
        stream,
        muted,
    });
}

async fn wait_opt_deadline(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

async fn flush_volume_prefs_blocking(store_dir: &std::path::Path, prefs: &PersistedRtcPrefs) {
    let dir = store_dir.to_path_buf();
    let snapshot = prefs.clone();
    match tokio::task::spawn_blocking(move || save_rtc_prefs(&dir, &snapshot)).await {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            tracing::warn!(%err, "Failed persisting participant_volumes");
        }
        Err(err) => {
            tracing::warn!(%err, "participant_volumes save task panicked");
        }
    }
}

async fn recv_opt_flume<T>(rx: Option<&flume::Receiver<T>>) -> Option<T> {
    match rx {
        Some(r) => r.recv_async().await.ok(),
        None => std::future::pending().await,
    }
}

#[inline]
pub(super) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[inline]
fn cue_settings_from_prefs(prefs: &PersistedRtcPrefs) -> CallCueSettings {
    CallCueSettings {
        volume: sanitize_cue_sounds_volume(prefs.cue_sounds_volume),
        join_leave_enabled: prefs.cue_join_leave_enabled,
        mute_deafen_enabled: prefs.cue_mute_deafen_enabled,
        ringtone_enabled: prefs.cue_ringtone_enabled,
    }
}

pub(super) trait InCallCueSink {
    fn play_local_cue(
        &self,
        samples_48k_stereo: Arc<[f32]>,
        gain: f32,
        bypass_deafen: bool,
    ) -> bool;
}

impl InCallCueSink for CpalAudioDevice {
    fn play_local_cue(
        &self,
        samples_48k_stereo: Arc<[f32]>,
        gain: f32,
        bypass_deafen: bool,
    ) -> bool {
        CpalAudioDevice::play_local_cue(self, samples_48k_stereo, gain, bypass_deafen)
    }
}

pub(super) fn play_in_call_cue(
    decision: CallCuePlaybackDecision,
    cue_sink: &impl InCallCueSink,
) -> bool {
    play_in_call_cue_clip(
        decision.cue.as_decoded_clip(),
        decision.gain,
        decision.bypass_deafen,
        cue_sink,
    )
}

pub(super) fn play_in_call_cue_clip(
    clip: Arc<DecodedSoundClip>,
    gain: f32,
    bypass_deafen: bool,
    cue_sink: &impl InCallCueSink,
) -> bool {
    cue_sink.play_local_cue(Arc::clone(&clip.samples_48k_stereo), gain, bypass_deafen)
}

pub(super) fn resolve_in_call_state_change_cue(
    was_deafened: bool,
    was_mic_muted: bool,
    was_ptt_pressed: bool,
    ui_state: &UiRtcState,
    cue_settings: &CallCueSettings,
) -> Option<CallCuePlaybackDecision> {
    if ui_state.deafened != was_deafened {
        CallCueTracker::on_local_deafened_changed(ui_state.deafened, cue_settings)
    } else if ui_state.mic_muted != was_mic_muted {
        CallCueTracker::on_local_mic_muted_changed(ui_state.mic_muted, cue_settings)
    } else if matches!(
        ui_state.voice_input_mode,
        UiVoiceInputMode::PushToTalk { .. }
    ) && !ui_state.mic_muted
        && ui_state.ptt_pressed != was_ptt_pressed
    {
        CallCueTracker::on_local_mic_muted_changed(!ui_state.ptt_pressed, cue_settings)
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub(super) const ONE_SHOT_HARDWARE_DRAIN: Duration = Duration::from_millis(250);
#[cfg(target_os = "windows")]
pub(super) const ONE_SHOT_HARDWARE_DRAIN: Duration = Duration::from_millis(200);
pub(super) const ONE_SHOT_CALLBACK_WARMUP_TIMEOUT: Duration = Duration::from_millis(300);
pub(super) const ONE_SHOT_IDLE_CLOSE: Duration = Duration::from_millis(300);
pub(super) const ONE_SHOT_PAIR_GAP: Duration = Duration::from_millis(140);
const ONE_SHOT_POLL_INTERVAL: Duration = Duration::from_millis(10);
const ONE_SHOT_CUE_SAFETY_MARGIN: Duration = Duration::from_millis(600);
const ONE_SHOT_MAX_PENDING_FOLLOWUPS: usize = 8;

#[derive(Debug, Clone, Copy)]
pub(super) struct OneShotCueTimings {
    pub(super) warmup_timeout: Duration,
    pub(super) pair_gap: Duration,
    pub(super) hardware_drain: Duration,
    pub(super) idle_close: Duration,
    pub(super) poll_interval: Duration,
    pub(super) safety_margin: Duration,
}

impl Default for OneShotCueTimings {
    fn default() -> Self {
        Self {
            warmup_timeout: ONE_SHOT_CALLBACK_WARMUP_TIMEOUT,
            pair_gap: ONE_SHOT_PAIR_GAP,
            hardware_drain: ONE_SHOT_HARDWARE_DRAIN,
            idle_close: ONE_SHOT_IDLE_CLOSE,
            poll_interval: ONE_SHOT_POLL_INTERVAL,
            safety_margin: ONE_SHOT_CUE_SAFETY_MARGIN,
        }
    }
}

pub(super) trait OneShotCueSession: Send {
    fn callback_count(&self) -> u64;
    fn has_active_cues(&self) -> bool;
    fn enqueue_cue(&self, samples_48k_stereo: Arc<[f32]>, gain: f32) -> bool;
    fn stop(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

pub(super) type OneShotOpenFuture<'a> =
    Pin<Box<dyn Future<Output = Result<Box<dyn OneShotCueSession>, RtcError>> + Send + 'a>>;

pub(super) trait OneShotCueBackend: Send + Sync + 'static {
    fn open_session(&self) -> OneShotOpenFuture<'_>;
}

struct CpalOneShotCueSession {
    device: CpalAudioDevice,
    session: ratrix_rtc::LocalPlaybackSession,
}

impl OneShotCueSession for CpalOneShotCueSession {
    fn callback_count(&self) -> u64 {
        self.session.callback_count()
    }

    fn has_active_cues(&self) -> bool {
        self.session.has_active_cues()
    }

    fn enqueue_cue(&self, samples_48k_stereo: Arc<[f32]>, gain: f32) -> bool {
        self.device.play_local_cue(samples_48k_stereo, gain, true)
    }

    fn stop(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            self.session.stop().await;
        })
    }
}

pub(super) struct CpalOneShotCueBackend {
    audio_selection: Arc<StdMutex<AudioDeviceSelection>>,
}

impl OneShotCueBackend for CpalOneShotCueBackend {
    fn open_session(&self) -> OneShotOpenFuture<'_> {
        let selection = Arc::clone(&self.audio_selection);
        Box::pin(async move {
            let device = CpalAudioDevice::with_selection(selection);
            let session = device.start_playback_output().await?;
            Ok(Box::new(CpalOneShotCueSession { device, session }) as Box<dyn OneShotCueSession>)
        })
    }
}

struct OneShotCueBatch {
    clips: Vec<Arc<DecodedSoundClip>>,
    gain: f32,
}

/// Single-owner reusable ephemeral one-shot cue session controller.
///
/// Routes one-shot cues through `LocalCueMixer` (bypassing `PlaybackRingReader`'s pre-roll
/// holdback and `PLAYBACK_MAX_QUEUED_MS` tail cap), reuses the active stream across rapid triggers
/// without aborting or chopping in-flight cues, drains hardware buffers cleanly after consumption,
/// and tears the OS audio stream down automatically after a short idle-close window.
pub(super) struct OneShotCueController<B: OneShotCueBackend = CpalOneShotCueBackend> {
    backend: Arc<B>,
    timings: OneShotCueTimings,
    tx: Option<mpsc::Sender<OneShotCueBatch>>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
    join: Option<JoinHandle<()>>,
}

impl OneShotCueController<CpalOneShotCueBackend> {
    fn new_cpal(audio_selection: Arc<StdMutex<AudioDeviceSelection>>) -> Self {
        Self::with_backend(
            Arc::new(CpalOneShotCueBackend { audio_selection }),
            OneShotCueTimings::default(),
        )
    }
}

impl<B: OneShotCueBackend> OneShotCueController<B> {
    pub(super) fn with_backend(backend: Arc<B>, timings: OneShotCueTimings) -> Self {
        Self {
            backend,
            timings,
            tx: None,
            stop: Arc::new(AtomicBool::new(false)),
            stop_notify: Arc::new(Notify::new()),
            join: None,
        }
    }

    #[cfg(test)]
    pub(super) fn is_worker_active(&self) -> bool {
        self.join.as_ref().is_some_and(|j| !j.is_finished())
    }

    pub(super) async fn enqueue(&mut self, clips: Vec<Arc<DecodedSoundClip>>, gain: f32) {
        let clamped_gain = sanitize_cue_sounds_volume(gain);
        if clips.is_empty() || clamped_gain <= 0.0 {
            return;
        }

        if self.join.as_ref().is_some_and(JoinHandle::is_finished) {
            self.tx = None;
            self.join = None;
        }

        let mut batch = OneShotCueBatch {
            clips,
            gain: clamped_gain,
        };

        if let Some(tx) = self.tx.as_ref() {
            match tx.try_send(batch) {
                Ok(()) => return,
                Err(mpsc::error::TrySendError::Full(_)) => return,
                Err(mpsc::error::TrySendError::Closed(returned)) => {
                    batch = returned;
                    self.tx = None;
                }
            }
        }

        // Previous worker is closing on idle timeout; wait for it to finish stopping its OS stream
        // before spawning a fresh session so we never race two concurrent PipeWire/WASAPI streams.
        if let Some(prev_join) = self.join.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), prev_join).await;
        }

        let (tx, rx) = mpsc::channel::<OneShotCueBatch>(16);
        let _ = tx.try_send(batch);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_notify = Arc::new(Notify::new());
        let join = tokio::spawn(run_one_shot_cue_worker(
            Arc::clone(&self.backend),
            self.timings,
            rx,
            Arc::clone(&stop),
            Arc::clone(&stop_notify),
        ));
        self.tx = Some(tx);
        self.stop = stop;
        self.stop_notify = stop_notify;
        self.join = Some(join);
    }

    pub(super) async fn stop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.stop_notify.notify_waiters();
        self.tx = None;
        if let Some(join) = self.join.take() {
            let _ = tokio::time::timeout(Duration::from_millis(500), join).await;
        }
    }
}

impl<B: OneShotCueBackend> Drop for OneShotCueController<B> {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.stop_notify.notify_waiters();
        self.tx = None;
    }
}

async fn run_one_shot_cue_worker<B: OneShotCueBackend>(
    backend: Arc<B>,
    timings: OneShotCueTimings,
    mut rx: mpsc::Receiver<OneShotCueBatch>,
    stop: Arc<AtomicBool>,
    stop_notify: Arc<Notify>,
) {
    let first_batch = match rx.recv().await {
        Some(b) => b,
        None => return,
    };
    if stop.load(Ordering::Acquire) {
        return;
    }

    let mut session = match backend.open_session().await {
        Ok(s) => s,
        Err(err) => {
            tracing::debug!(%err, "One-shot cue audio output unavailable");
            return;
        }
    };

    // Wait for the first OS audio callback (`callback_count > 0`, bounded by `warmup_timeout`)
    // so cold SUSPENDED -> RUNNING sinks never swallow the opening attack of the cue.
    let warmup_deadline = tokio::time::Instant::now() + timings.warmup_timeout;
    while !stop.load(Ordering::Acquire) && session.callback_count() == 0 {
        let now = tokio::time::Instant::now();
        if now >= warmup_deadline {
            break;
        }
        let step = timings.poll_interval.min(warmup_deadline - now);
        tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            _ = tokio::time::sleep(step) => {}
        }
    }

    if stop.load(Ordering::Acquire) {
        session.stop().await;
        return;
    }

    let mut pending_followups: VecDeque<(Arc<DecodedSoundClip>, f32)> = VecDeque::new();
    let mut cue_safety_deadline: Option<tokio::time::Instant> = None;
    let mut pair_gap_deadline: Option<tokio::time::Instant> = None;
    let mut idle_close_deadline: Option<tokio::time::Instant> = None;
    let mut rx_closed = false;

    let enqueue_batch =
        |batch: OneShotCueBatch,
         session: &dyn OneShotCueSession,
         pending_followups: &mut VecDeque<(Arc<DecodedSoundClip>, f32)>,
         cue_safety_deadline: &mut Option<tokio::time::Instant>,
         pair_gap_deadline: &mut Option<tokio::time::Instant>,
         idle_close_deadline: &mut Option<tokio::time::Instant>| {
            let mut iter = batch.clips.into_iter();
            if let Some(first) = iter.next() {
                if session.enqueue_cue(Arc::clone(&first.samples_48k_stereo), batch.gain) {
                    let deadline = tokio::time::Instant::now()
                        + Duration::from_millis(first.duration_ms)
                        + timings.safety_margin;
                    *cue_safety_deadline = Some(match *cue_safety_deadline {
                        Some(prev) => prev.max(deadline),
                        None => deadline,
                    });
                    *pair_gap_deadline = None;
                    *idle_close_deadline = None;
                }
                for extra in iter {
                    if pending_followups.len() < ONE_SHOT_MAX_PENDING_FOLLOWUPS {
                        pending_followups.push_back((extra, batch.gain));
                    }
                }
            }
        };

    enqueue_batch(
        first_batch,
        session.as_ref(),
        &mut pending_followups,
        &mut cue_safety_deadline,
        &mut pair_gap_deadline,
        &mut idle_close_deadline,
    );

    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }

        if !rx_closed {
            while let Ok(batch) = rx.try_recv() {
                enqueue_batch(
                    batch,
                    session.as_ref(),
                    &mut pending_followups,
                    &mut cue_safety_deadline,
                    &mut pair_gap_deadline,
                    &mut idle_close_deadline,
                );
            }
        }

        let now = tokio::time::Instant::now();
        let active_timed_out = cue_safety_deadline.is_some_and(|d| now >= d);
        let cues_still_active = session.has_active_cues() && !active_timed_out;

        if cues_still_active {
            let next_poll = now + timings.poll_interval;
            tokio::select! {
                biased;
                _ = stop_notify.notified() => break,
                maybe_batch = rx.recv(), if !rx_closed => {
                    match maybe_batch {
                        Some(batch) => enqueue_batch(
                            batch,
                            session.as_ref(),
                            &mut pending_followups,
                            &mut cue_safety_deadline,
                            &mut pair_gap_deadline,
                            &mut idle_close_deadline,
                        ),
                        None => {
                            rx_closed = true;
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(next_poll) => {}
            }
            continue;
        }

        cue_safety_deadline = None;

        if !pending_followups.is_empty() {
            let gap_deadline = *pair_gap_deadline.get_or_insert_with(|| now + timings.pair_gap);
            if now >= gap_deadline {
                pair_gap_deadline = None;
                if let Some((clip, gain)) = pending_followups.pop_front() {
                    if session.enqueue_cue(Arc::clone(&clip.samples_48k_stereo), gain) {
                        cue_safety_deadline = Some(
                            tokio::time::Instant::now()
                                + Duration::from_millis(clip.duration_ms)
                                + timings.safety_margin,
                        );
                        idle_close_deadline = None;
                    }
                }
                continue;
            }
            tokio::select! {
                biased;
                _ = stop_notify.notified() => break,
                maybe_batch = rx.recv(), if !rx_closed => {
                    match maybe_batch {
                        Some(batch) => enqueue_batch(
                            batch,
                            session.as_ref(),
                            &mut pending_followups,
                            &mut cue_safety_deadline,
                            &mut pair_gap_deadline,
                            &mut idle_close_deadline,
                        ),
                        None => {
                            rx_closed = true;
                            if stop.load(Ordering::Acquire) {
                                break;
                            }
                        }
                    }
                }
                _ = tokio::time::sleep_until(gap_deadline) => {}
            }
            continue;
        }

        let close_deadline = *idle_close_deadline
            .get_or_insert_with(|| now + timings.hardware_drain + timings.idle_close);
        if now >= close_deadline {
            if !rx_closed {
                rx.close();
                rx_closed = true;
                let mut raced = false;
                while let Ok(batch) = rx.try_recv() {
                    enqueue_batch(
                        batch,
                        session.as_ref(),
                        &mut pending_followups,
                        &mut cue_safety_deadline,
                        &mut pair_gap_deadline,
                        &mut idle_close_deadline,
                    );
                    raced = true;
                }
                if raced {
                    continue;
                }
            }
            break;
        }

        tokio::select! {
            biased;
            _ = stop_notify.notified() => break,
            maybe_batch = rx.recv(), if !rx_closed => {
                match maybe_batch {
                    Some(batch) => enqueue_batch(
                        batch,
                        session.as_ref(),
                        &mut pending_followups,
                        &mut cue_safety_deadline,
                        &mut pair_gap_deadline,
                        &mut idle_close_deadline,
                    ),
                    None => {
                        rx_closed = true;
                        if stop.load(Ordering::Acquire) {
                            break;
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(close_deadline) => {}
        }
    }

    session.stop().await;
}
