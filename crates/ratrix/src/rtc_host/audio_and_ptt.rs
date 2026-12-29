//! Global Push-to-Talk session orchestration, audio-device refresh/watch policy,
//! idle mic-test loopback, and video forwarder cancellation helpers.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex as StdMutex,
    },
};

use ratrix_media::{
    is_dummy_or_null_sink, normalize_audio_devices, AudioChannels, AudioDeviceChangeEvent,
    AudioDeviceChangeKind, AudioDeviceDirection, AudioDeviceInfo, GlobalHotkeyBackendStatus,
    GlobalHotkeySpec, GlobalHotkeysBackend, GlobalHotkeysSession, GlobalHotkeysStartOutcome,
    GlobalPttBackend, GlobalPttSession, HardwareCapabilities, MediaError, PlatformGlobalHotkeys,
    PlatformGlobalPtt, PttShortcutSpec,
};
use ratrix_rtc::{
    enumerate_cpal_audio_devices, AudioDeviceSelection, CpalAudioDevice, LocalAudioDevice,
    VoiceGate, VoiceInputMode, VoiceProfile,
};
use ratrix_ui::{
    rtc_bridge::{UiAudioDeviceDirection, UiAudioDeviceNotice},
    GlobalHotkeysStatus, KeyChord, KeybindAction, KeybindingsConfig, RtcViewEvent, UiMicMeter,
    UiPttConfig, UiRtcState, UiVideoFrameSender,
};
use tokio::{sync::oneshot, task::JoinHandle};

use super::{
    bridge_convert::{
        from_global_hotkey_backend_status, from_hardware_caps, to_media_hotkey_chord,
    },
    lock_unpoisoned, now_ms,
};

const IDLE_MIC_METER_THROTTLE_MS: u64 = 50;

pub(super) trait HostPttSessionHandle: Send + 'static {
    fn bound_trigger(&self) -> Option<&str>;
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl HostPttSessionHandle for GlobalPttSession {
    fn bound_trigger(&self) -> Option<&str> {
        GlobalPttSession::bound_trigger(self)
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = self.stop().await;
        })
    }
}

pub(super) trait HostPttBackend: Send + Sync {
    type Session: HostPttSessionHandle;

    fn start(
        &self,
        shortcut: PttShortcutSpec,
    ) -> impl Future<Output = Result<Self::Session, MediaError>> + Send;
}

impl HostPttBackend for PlatformGlobalPtt {
    type Session = GlobalPttSession;

    fn start(
        &self,
        shortcut: PttShortcutSpec,
    ) -> impl Future<Output = Result<Self::Session, MediaError>> + Send {
        GlobalPttBackend::start(self, shortcut)
    }
}

pub(super) async fn sync_host_ptt_session(
    mode: VoiceInputMode,
    should_run: bool,
    ptt_config: &mut UiPttConfig,
    ptt_session: &mut Option<GlobalPttSession>,
) {
    sync_host_ptt_session_with(
        &PlatformGlobalPtt,
        mode,
        should_run,
        ptt_config,
        ptt_session,
    )
    .await;
}

pub(super) async fn sync_host_ptt_session_with<P: HostPttBackend>(
    backend: &P,
    mode: VoiceInputMode,
    should_run: bool,
    ptt_config: &mut UiPttConfig,
    ptt_session: &mut Option<P::Session>,
) {
    if should_run && matches!(mode, VoiceInputMode::PushToTalk { .. }) {
        if ptt_session.is_none() {
            let spec = PttShortcutSpec {
                id: "ratrix-ptt".to_owned(),
                description: "Ratrix Push-to-Talk".to_owned(),
                preferred_trigger: Some(ptt_config.preferred_trigger.clone()),
            };
            match backend.start(spec).await {
                Ok(sess) => {
                    ptt_config.bound_trigger = sess.bound_trigger().map(str::to_owned);
                    ptt_config.backend_status = "ACTIVE".to_owned();
                    *ptt_session = Some(sess);
                }
                Err(err) => {
                    ptt_config.backend_status = format!("UNAVAILABLE ({err})");
                    tracing::warn!(%err, "Global Push-to-Talk unavailable; UI [HOLD PTT] remains usable");
                }
            }
        }
    } else {
        stop_host_ptt_with(ptt_session, ptt_config).await;
    }
}

pub(super) async fn stop_host_ptt(
    ptt_session: &mut Option<GlobalPttSession>,
    ptt_config: &mut UiPttConfig,
) {
    stop_host_ptt_with(ptt_session, ptt_config).await;
}

async fn stop_host_ptt_with<S: HostPttSessionHandle>(
    ptt_session: &mut Option<S>,
    ptt_config: &mut UiPttConfig,
) {
    if let Some(mut sess) = ptt_session.take() {
        sess.stop_async().await;
    }
    ptt_config.backend_status = "STANDBY".to_owned();
}

/// Whether the current OS unifies Push-to-Talk (`ratrix-ptt`) inside the single shared global
/// hotkeys session (`true` on Linux Wayland/X11; `false` on Windows where Raw Input handles PTT
/// key-up without swallowing game keys while `RegisterHotKey` handles discrete action hotkeys).
#[inline]
pub(super) const fn unifies_ptt_in_global_hotkeys_session() -> bool {
    #[cfg(target_os = "linux")]
    {
        true
    }
    #[cfg(target_os = "windows")]
    {
        false
    }
}

/// Builds the ordered list of OS global hotkey specifications for enabled actions.
/// Returns an empty `Vec` when no global hotkeys (and no active unified PTT) are enabled,
/// guaranteeing the zero-idle-overhead fast path.
pub(super) fn build_desired_global_hotkey_specs(
    keybindings: &KeybindingsConfig,
    voice_input_mode: VoiceInputMode,
    ptt_should_run: bool,
    ptt_preferred_trigger: &str,
    include_ptt_in_unified_session: bool,
) -> Vec<GlobalHotkeySpec> {
    let mut specs = Vec::new();
    for action in [
        KeybindAction::ToggleMute,
        KeybindAction::ToggleDeafen,
        KeybindAction::DisconnectCall,
        KeybindAction::ToggleScreenshare,
    ] {
        if !keybindings.is_global_enabled(action) {
            continue;
        }
        let Some(id) = action.global_shortcut_id() else {
            continue;
        };
        let chord = keybindings.get(action).and_then(to_media_hotkey_chord);
        specs.push(GlobalHotkeySpec {
            id: id.to_owned(),
            description: action.global_shortcut_description().to_owned(),
            chord,
            is_hold: false,
        });
    }

    if include_ptt_in_unified_session {
        let ptt_mode_active =
            ptt_should_run && matches!(voice_input_mode, VoiceInputMode::PushToTalk { .. });
        if ptt_mode_active || keybindings.is_global_enabled(KeybindAction::PushToTalk) {
            let ptt_chord = keybindings
                .get(KeybindAction::PushToTalk)
                .cloned()
                .or_else(|| KeyChord::parse_trigger_string(ptt_preferred_trigger))
                .and_then(|c| to_media_hotkey_chord(&c));
            specs.push(GlobalHotkeySpec {
                id: "ratrix-ptt".to_owned(),
                description: KeybindAction::PushToTalk
                    .global_shortcut_description()
                    .to_owned(),
                chord: ptt_chord,
                is_hold: true,
            });
        }
    }

    specs
}

pub(super) trait HostGlobalHotkeysSessionHandle: Send + 'static {
    fn status(&self) -> &GlobalHotkeyBackendStatus;
    fn reconfigure_async(
        &mut self,
        specs: Vec<GlobalHotkeySpec>,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<GlobalHotkeyBackendStatus>, MediaError>> + Send + '_>,
    >;
    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>>;
}

impl HostGlobalHotkeysSessionHandle for GlobalHotkeysSession {
    fn status(&self) -> &GlobalHotkeyBackendStatus {
        GlobalHotkeysSession::status(self)
    }

    fn reconfigure_async(
        &mut self,
        specs: Vec<GlobalHotkeySpec>,
    ) -> Pin<
        Box<dyn Future<Output = Result<Option<GlobalHotkeyBackendStatus>, MediaError>> + Send + '_>,
    > {
        Box::pin(async move { self.reconfigure(specs).await })
    }

    fn stop_async(&mut self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
        Box::pin(async move {
            let _ = self.stop().await;
        })
    }
}

pub(super) enum HostGlobalHotkeysStart<S> {
    Inactive,
    Started(S),
    Unsupported { reason: String },
}

pub(super) trait HostGlobalHotkeysBackend: Send + Sync {
    type Session: HostGlobalHotkeysSessionHandle;

    fn start(
        &self,
        specs: Vec<GlobalHotkeySpec>,
    ) -> impl Future<Output = HostGlobalHotkeysStart<Self::Session>> + Send;
}

impl HostGlobalHotkeysBackend for PlatformGlobalHotkeys {
    type Session = GlobalHotkeysSession;

    async fn start(&self, specs: Vec<GlobalHotkeySpec>) -> HostGlobalHotkeysStart<Self::Session> {
        match GlobalHotkeysBackend::start(self, specs).await {
            GlobalHotkeysStartOutcome::Inactive => HostGlobalHotkeysStart::Inactive,
            GlobalHotkeysStartOutcome::Started(sess) => HostGlobalHotkeysStart::Started(sess),
            GlobalHotkeysStartOutcome::Unsupported { reason } => {
                HostGlobalHotkeysStart::Unsupported { reason }
            }
        }
    }
}

pub(super) fn sync_ptt_config_from_global_status(
    status: &GlobalHotkeysStatus,
    ptt_registered: bool,
    ptt_config: &mut UiPttConfig,
) {
    if !ptt_registered {
        ptt_config.backend_status = "STANDBY".to_owned();
        return;
    }
    match status {
        GlobalHotkeysStatus::Inactive => {
            ptt_config.backend_status = "STANDBY".to_owned();
        }
        GlobalHotkeysStatus::Active { .. } => {
            ptt_config.backend_status = "ACTIVE".to_owned();
        }
        GlobalHotkeysStatus::PortalConfigured { bound_triggers, .. } => {
            ptt_config.backend_status = "ACTIVE".to_owned();
            if let Some(trig) = bound_triggers.get(&KeybindAction::PushToTalk) {
                ptt_config.bound_trigger = Some(trig.clone());
            }
        }
        GlobalHotkeysStatus::Unsupported { reason } => {
            ptt_config.backend_status = format!("UNAVAILABLE ({reason})");
        }
        GlobalHotkeysStatus::Conflict { actions, .. } => {
            if actions.contains(&KeybindAction::PushToTalk) {
                ptt_config.backend_status = "CONFLICT".to_owned();
            } else {
                ptt_config.backend_status = "ACTIVE".to_owned();
            }
        }
    }
}

pub(super) async fn sync_host_global_hotkeys_session(
    desired_specs: Vec<GlobalHotkeySpec>,
    last_specs: &mut Vec<GlobalHotkeySpec>,
    status_out: &mut GlobalHotkeysStatus,
    ptt_config: &mut UiPttConfig,
    session: &mut Option<GlobalHotkeysSession>,
    force_restart: bool,
) -> bool {
    sync_host_global_hotkeys_session_with(
        &PlatformGlobalHotkeys,
        desired_specs,
        last_specs,
        status_out,
        ptt_config,
        session,
        unifies_ptt_in_global_hotkeys_session(),
        force_restart,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn sync_host_global_hotkeys_session_with<B: HostGlobalHotkeysBackend>(
    backend: &B,
    desired_specs: Vec<GlobalHotkeySpec>,
    last_specs: &mut Vec<GlobalHotkeySpec>,
    status_out: &mut GlobalHotkeysStatus,
    ptt_config: &mut UiPttConfig,
    session: &mut Option<B::Session>,
    sync_ptt_status: bool,
    force_restart: bool,
) -> bool {
    let ptt_requested = desired_specs.iter().any(|s| s.id == "ratrix-ptt");

    if desired_specs.is_empty() {
        let had_session = session.is_some();
        let was_active = *status_out != GlobalHotkeysStatus::Inactive;
        if let Some(mut sess) = session.take() {
            sess.stop_async().await;
        }
        last_specs.clear();
        *status_out = GlobalHotkeysStatus::Inactive;
        if sync_ptt_status {
            sync_ptt_config_from_global_status(status_out, false, ptt_config);
        }
        return had_session || was_active;
    }

    if !force_restart && *last_specs == desired_specs {
        return false;
    }

    // Attempt zero-respawn live reconfigure if a session is already running.
    if !force_restart {
        if let Some(sess) = session.as_mut() {
            if let Ok(Some(next_backend_status)) =
                sess.reconfigure_async(desired_specs.clone()).await
            {
                let next_status = from_global_hotkey_backend_status(&next_backend_status);
                *last_specs = desired_specs;
                *status_out = next_status;
                if sync_ptt_status {
                    sync_ptt_config_from_global_status(status_out, ptt_requested, ptt_config);
                }
                return true;
            }
        }
    }

    if let Some(mut sess) = session.take() {
        sess.stop_async().await;
    }

    *last_specs = desired_specs.clone();
    match backend.start(desired_specs).await {
        HostGlobalHotkeysStart::Inactive => {
            *status_out = GlobalHotkeysStatus::Inactive;
        }
        HostGlobalHotkeysStart::Started(sess) => {
            *status_out = from_global_hotkey_backend_status(sess.status());
            *session = Some(sess);
        }
        HostGlobalHotkeysStart::Unsupported { reason } => {
            *status_out = GlobalHotkeysStatus::Unsupported { reason };
        }
    }

    if sync_ptt_status {
        sync_ptt_config_from_global_status(status_out, ptt_requested, ptt_config);
    }
    true
}

pub(super) async fn stop_host_global_hotkeys(
    session: &mut Option<GlobalHotkeysSession>,
    last_specs: &mut Vec<GlobalHotkeySpec>,
    status_out: &mut GlobalHotkeysStatus,
    ptt_config: &mut UiPttConfig,
) {
    if let Some(mut sess) = session.take() {
        sess.stop_async().await;
    }
    last_specs.clear();
    *status_out = GlobalHotkeysStatus::Inactive;
    if unifies_ptt_in_global_hotkeys_session() {
        ptt_config.backend_status = "STANDBY".to_owned();
    }
}

/// Combines the platform probe with `cpal`'s enumeration into the selectable device list.
pub(super) fn merge_audio_device_lists(
    probed: Vec<AudioDeviceInfo>,
    cpal: Vec<AudioDeviceInfo>,
) -> Vec<AudioDeviceInfo> {
    // WASAPI reports the communications default, which is what Ratrix opens; `cpal` reports the
    // console default, which would mark a second device as default.
    #[cfg(target_os = "windows")]
    let cpal = {
        let mut cpal = cpal;
        if probed.iter().any(|d| d.is_default) {
            cpal.iter_mut().for_each(|d| d.is_default = false);
        }
        cpal
    };
    let mut merged = probed;
    merged.extend(cpal);
    normalize_audio_devices(merged)
}

pub(super) async fn refresh_audio_devices(
    hardware_caps: &mut HardwareCapabilities,
    ui_state: &mut UiRtcState,
) {
    // Always probe afresh: a startup snapshot would keep unplugged devices listed forever.
    #[cfg(target_os = "linux")]
    let probe = ratrix_media::linux::probe::probe_pipewire_audio_devices;
    #[cfg(target_os = "windows")]
    let probe = ratrix_media::windows::probe_windows_audio_devices;
    let (live_inputs, live_outputs) = tokio::task::spawn_blocking(probe).await.unwrap_or_default();

    let (cpal_inputs, cpal_outputs) = tokio::task::spawn_blocking(enumerate_cpal_audio_devices)
        .await
        .unwrap_or_default();

    hardware_caps.audio_inputs = merge_audio_device_lists(live_inputs, cpal_inputs);
    hardware_caps.audio_outputs = merge_audio_device_lists(live_outputs, cpal_outputs);
    ui_state.hardware = from_hardware_caps(hardware_caps);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct AudioDeviceWatchAction {
    pub(super) direction: AudioDeviceDirection,
    /// `Some(target)` instructs the host to immediately rebind (`None` inside means follow OS
    /// default; `Some(name)` pins `name`).
    pub(super) rebind_to: Option<Option<String>>,
    /// When `false`, fallback applies in memory only so temporarily unplugged pinned devices stay
    /// saved in `rtc_prefs.json` and can trigger `PinnedReturned` after replug or restart.
    pub(super) persist_rebind: bool,
    pub(super) notice: Option<UiAudioDeviceNotice>,
}

/// Pure policy state machine translating OS audio-device change events into rebind actions and
/// bottom-right toast notices (`System Default` auto-switch, healthy pinned prompt, missing
/// pinned fallback, and returned pinned prompt).
#[derive(Debug, Clone, Default)]
pub(super) struct AudioDeviceWatchState {
    last_default_input: Option<String>,
    last_default_output: Option<String>,
    missing_pinned_input: Option<String>,
    missing_pinned_output: Option<String>,
}

impl AudioDeviceWatchState {
    pub(super) fn from_devices(inputs: &[AudioDeviceInfo], outputs: &[AudioDeviceInfo]) -> Self {
        Self {
            last_default_input: default_device_name(inputs),
            last_default_output: default_device_name(outputs),
            missing_pinned_input: None,
            missing_pinned_output: None,
        }
    }

    pub(super) fn note_explicit_selection(&mut self, direction: AudioDeviceDirection) {
        match direction {
            AudioDeviceDirection::Input => self.missing_pinned_input = None,
            AudioDeviceDirection::Output => self.missing_pinned_output = None,
        }
    }

    #[cfg(test)]
    pub(super) fn evaluate(
        &mut self,
        event: &AudioDeviceChangeEvent,
        selected_input: Option<&str>,
        selected_output: Option<&str>,
        inputs: &[AudioDeviceInfo],
        outputs: &[AudioDeviceInfo],
    ) -> Vec<AudioDeviceWatchAction> {
        self.evaluate_with_routing(
            event,
            selected_input,
            selected_output,
            inputs,
            outputs,
            false,
        )
    }

    pub(super) fn evaluate_with_routing(
        &mut self,
        event: &AudioDeviceChangeEvent,
        selected_input: Option<&str>,
        selected_output: Option<&str>,
        inputs: &[AudioDeviceInfo],
        outputs: &[AudioDeviceInfo],
        auto_follows_os_default: bool,
    ) -> Vec<AudioDeviceWatchAction> {
        let mut actions = Vec::new();
        let (direction, selected, devices, last_default_slot, missing_pinned_slot) =
            match event.direction {
                AudioDeviceDirection::Input => (
                    AudioDeviceDirection::Input,
                    selected_input,
                    inputs,
                    &mut self.last_default_input,
                    &mut self.missing_pinned_input,
                ),
                AudioDeviceDirection::Output => (
                    AudioDeviceDirection::Output,
                    selected_output,
                    outputs,
                    &mut self.last_default_output,
                    &mut self.missing_pinned_output,
                ),
            };
        let ui_dir = match direction {
            AudioDeviceDirection::Input => UiAudioDeviceDirection::Input,
            AudioDeviceDirection::Output => UiAudioDeviceDirection::Output,
        };

        let new_default = default_device_name(devices)
            .or_else(|| event.device_id.clone().filter(|s| !s.trim().is_empty()));
        let default_changed = match (&new_default, &*last_default_slot) {
            (Some(new_d), Some(old_d)) => !new_d.eq_ignore_ascii_case(old_d),
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (None, None) => matches!(event.kind, AudioDeviceChangeKind::DefaultChanged),
        };
        let prev_default = last_default_slot.clone();
        if let Some(ref d) = new_default {
            *last_default_slot = Some(d.clone());
        }

        // Case 1: User previously had a pinned device that vanished and we fell back. Check if
        // that device has returned so we can offer [Switch back] / [Keep].
        if let Some(missing_name) = missing_pinned_slot.clone() {
            if device_list_contains(devices, &missing_name) {
                *missing_pinned_slot = None;
                actions.push(AudioDeviceWatchAction {
                    direction,
                    rebind_to: None,
                    persist_rebind: false,
                    notice: Some(UiAudioDeviceNotice::PinnedReturned {
                        direction: ui_dir,
                        device_name: missing_name,
                    }),
                });
                return actions;
            }
        }

        match selected {
            // Case 2: Following System Default -> auto-switch immediately + [Keep] / [Revert].
            // When Linux native PipeWire is active, untargeted streams follow OS default changes
            // automatically, so only rebuild on genuine `DeviceDisconnected` events.
            None => {
                if default_changed
                    || matches!(event.kind, AudioDeviceChangeKind::DeviceDisconnected)
                {
                    if let Some(new_dev) = new_default {
                        let needs_rebind = !auto_follows_os_default
                            || matches!(event.kind, AudioDeviceChangeKind::DeviceDisconnected);
                        actions.push(AudioDeviceWatchAction {
                            direction,
                            rebind_to: needs_rebind.then_some(None),
                            persist_rebind: false,
                            notice: Some(UiAudioDeviceNotice::AutoSwitched {
                                direction: ui_dir,
                                new_device: new_dev,
                                previous_device: prev_default,
                            }),
                        });
                    }
                }
            }
            // Case 3: Specific device is pinned.
            Some(pinned_name) => {
                let pinned_present = device_list_contains(devices, pinned_name);
                if !pinned_present {
                    // Pinned device disappeared -> immediate in-memory fallback to live default
                    // WITHOUT wiping the saved preference on disk, preserving `PinnedReturned`.
                    *missing_pinned_slot = Some(pinned_name.to_owned());
                    let fallback_label = new_default.unwrap_or_else(|| "System Default".to_owned());
                    actions.push(AudioDeviceWatchAction {
                        direction,
                        rebind_to: Some(None),
                        persist_rebind: false,
                        notice: Some(UiAudioDeviceNotice::Fallback {
                            direction: ui_dir,
                            fallback_device: fallback_label,
                            missing_device: pinned_name.to_owned(),
                        }),
                    });
                } else if default_changed {
                    // Pinned device still healthy while OS default changed -> prompt [Switch] / [Keep].
                    if let Some(new_dev) = new_default {
                        if !new_dev.eq_ignore_ascii_case(pinned_name) {
                            actions.push(AudioDeviceWatchAction {
                                direction,
                                rebind_to: None,
                                persist_rebind: false,
                                notice: Some(UiAudioDeviceNotice::DefaultChangedPrompt {
                                    direction: ui_dir,
                                    new_device: new_dev,
                                }),
                            });
                        }
                    }
                }
            }
        }

        actions
    }
}

pub(super) fn default_device_name(devices: &[AudioDeviceInfo]) -> Option<String> {
    devices
        .iter()
        .find(|d| d.is_default && !is_dummy_or_null_sink(&d.name, d.node_name.as_deref()))
        .or_else(|| {
            devices
                .iter()
                .find(|d| !is_dummy_or_null_sink(&d.name, d.node_name.as_deref()))
        })
        .or_else(|| devices.iter().find(|d| d.is_default))
        .or_else(|| devices.first())
        .map(|d| d.name.clone())
}

fn device_list_contains(devices: &[AudioDeviceInfo], target: &str) -> bool {
    let target_trim = target.trim();
    devices
        .iter()
        .any(|d| d.name.trim().eq_ignore_ascii_case(target_trim))
}

pub(super) async fn start_idle_mic_test(
    audio_selection: Arc<StdMutex<AudioDeviceSelection>>,
    voice_gate: Arc<StdMutex<VoiceGate>>,
    loopback_enabled: Arc<AtomicBool>,
    meter_tx: flume::Sender<UiMicMeter>,
    evt_tx: flume::Sender<RtcViewEvent>,
) -> Result<(oneshot::Sender<()>, JoinHandle<()>), String> {
    let playback_selection = Arc::clone(&audio_selection);
    let mut mic_sess = CpalAudioDevice::with_selection(audio_selection)
        .start_mic_capture(AudioChannels::Mono)
        .await
        .map_err(|e| {
            format!(
                "Failed opening microphone for test: {}",
                ratrix_rtc::classify_audio_device_error(&e.to_string(), true)
            )
        })?;
    let rx = mic_sess
        .take_receiver()
        .ok_or_else(|| "microphone session missing receiver".to_owned())?;
    let (stop_tx, mut stop_rx) = oneshot::channel::<()>();

    let task = tokio::spawn(async move {
        let mut last_emit_ms = 0u64;
        let mut loopback_sess: Option<ratrix_rtc::LocalPlaybackSession> = None;
        loop {
            tokio::select! {
                biased;
                _ = &mut stop_rx => break,
                maybe_frame = rx.recv() => {
                    let Some(frame) = maybe_frame else {
                        let _ = evt_tx.try_send(RtcViewEvent::MicLevelUpdated(UiMicMeter::default()));
                        let _ = evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                            scope: "mic_test".to_owned(),
                            message: "Microphone audio device disconnected during mic test.".to_owned(),
                        });
                        break;
                    };
                    let ts_ms = now_ms();
                    let want_loopback = loopback_enabled.load(Ordering::Acquire);
                    if want_loopback && loopback_sess.is_none() {
                        match CpalAudioDevice::with_selection(Arc::clone(&playback_selection))
                            .start_playback_output()
                            .await
                        {
                            Ok(pb) => {
                                pb.set_output_muted(false);
                                loopback_sess = Some(pb);
                            }
                            Err(err) => {
                                loopback_enabled.store(false, Ordering::Release);
                                let _ = evt_tx.try_send(RtcViewEvent::ErrorOccurred {
                                    scope: "mic_test".to_owned(),
                                    message: format!("Failed opening mic test playback: {err}"),
                                });
                            }
                        }
                    } else if !want_loopback {
                        if let Some(mut pb) = loopback_sess.take() {
                            pb.stop().await;
                        }
                    }

                    let decision = lock_unpoisoned(&voice_gate).evaluate_with_vad(
                        frame.samples(),
                        frame.vad_prob(),
                        ts_ms,
                        false,
                        false,
                    );
                    if let Some(ref pb) = loopback_sess {
                        let _ = pb.frames.send_drop_oldest(frame);
                    }
                    if ts_ms.saturating_sub(last_emit_ms) >= IDLE_MIC_METER_THROTTLE_MS {
                        last_emit_ms = ts_ms;
                        let _ = meter_tx.try_send(UiMicMeter {
                            rms_dbfs: decision.level.rms_dbfs,
                            peak_dbfs: decision.level.peak_dbfs,
                            gate_open: decision.transmit,
                            testing_idle_mic: true,
                        });
                    }
                }
            }
        }
        if let Some(mut pb) = loopback_sess.take() {
            pb.stop().await;
        }
        mic_sess.stop().await;
    });

    Ok((stop_tx, task))
}

pub(super) async fn stop_idle_mic_test(
    stop_tx: &mut Option<oneshot::Sender<()>>,
    task: &mut Option<JoinHandle<()>>,
    evt_tx: &flume::Sender<RtcViewEvent>,
) {
    let was_running = task.is_some();
    if let Some(tx) = stop_tx.take() {
        let _ = tx.send(());
    }
    if let Some(h) = task.take() {
        let _ = h.await;
    }
    if was_running {
        let _ = evt_tx.try_send(RtcViewEvent::MicLevelUpdated(UiMicMeter::default()));
    }
}

pub(super) fn stop_video_forwarder(tx: UiVideoFrameSender, handle: JoinHandle<()>) {
    tx.clear_pending();
    tx.close();
    handle.abort();
}

pub(super) fn abort_all_video_forwarders(
    forwarders: &mut HashMap<(String, String), (UiVideoFrameSender, JoinHandle<()>)>,
) {
    for (_, (tx, handle)) in forwarders.drain() {
        stop_video_forwarder(tx, handle);
    }
}

pub(super) fn abort_local_preview_forwarder(
    forwarder: &mut Option<(UiVideoFrameSender, JoinHandle<()>)>,
    evt_tx: Option<&flume::Sender<RtcViewEvent>>,
) {
    if let Some((tx, handle)) = forwarder.take() {
        stop_video_forwarder(tx, handle);
        if let Some(evt_tx) = evt_tx {
            let _ = evt_tx.try_send(RtcViewEvent::LocalScreensharePreviewDetached);
        }
    }
}

/// Lazy state machine for `SoundboardPlaybackHandle` so normal voice calls open zero
/// soundboard CPAL/PipeWire threads until the first soundboard clip actually plays.
pub(super) fn sync_audio_selection_voice_profile(
    selection: &StdMutex<AudioDeviceSelection>,
    profile: VoiceProfile,
) {
    lock_unpoisoned(selection).aec_enabled = profile.params().echo_cancellation;
}
