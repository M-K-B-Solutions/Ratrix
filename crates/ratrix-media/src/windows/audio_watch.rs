#![allow(unsafe_code)]

//! Windows WASAPI audio device / default endpoint / session disconnect watcher
//! (`ratrix-wasapi-devwatch`).
//!
//! Runs COM MTA initialization on a dedicated OS thread and registers:
//! - `IMMNotificationClient` (`OnDefaultDeviceChanged`, `OnDeviceStateChanged`, `OnDeviceAdded`,
//!   `OnDeviceRemoved`) on `MMDeviceEnumerator`.
//! - `IAudioSessionEvents` (`OnSessionDisconnected`) on the default render/capture endpoint
//!   sessions to detect format changes, device removal, and audio-server restarts promptly.
//!
//! All raw events pass through [`AudioDeviceEventDebouncer`] (400 ms per `(direction, device_id)`),
//! which coalesces Windows' 3× `OnDefaultDeviceChanged` role burst (`eConsole` / `eMultimedia` /
//! `eCommunications`).

use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};

use windows::{
    core::{implement, Result as WinResult, BOOL, GUID, PCWSTR},
    Win32::{
        Foundation::{PROPERTYKEY, RPC_E_CHANGED_MODE, S_FALSE, S_OK},
        Media::Audio::{
            eCapture, eCommunications, eConsole, eRender, AudioSessionDisconnectReason,
            AudioSessionState, DisconnectReasonDeviceRemoval,
            DisconnectReasonExclusiveModeOverride, DisconnectReasonFormatChanged,
            DisconnectReasonServerShutdown, EDataFlow, ERole, IAudioSessionControl,
            IAudioSessionEvents, IAudioSessionEvents_Impl, IAudioSessionManager,
            IMMDeviceEnumerator, IMMNotificationClient, IMMNotificationClient_Impl,
            MMDeviceEnumerator, DEVICE_STATE,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
        },
    },
};

use crate::{
    audio_watch::{
        AudioDeviceChangeEvent, AudioDeviceChangeKind, AudioDeviceEventDebouncer,
        AudioDeviceWatcherHandle, AUDIO_DEVICE_DEBOUNCE_WINDOW,
        AUDIO_DEVICE_WATCH_CHANNEL_CAPACITY,
    },
    error::MediaError,
    hardware::AudioDeviceDirection,
};

const POLL_INTERVAL: Duration = Duration::from_millis(100);

#[implement(IMMNotificationClient)]
struct NotificationClient {
    raw_tx: mpsc::Sender<AudioDeviceChangeEvent>,
}

impl NotificationClient {
    fn emit(&self, direction: AudioDeviceDirection, kind: AudioDeviceChangeKind, raw_id: &PCWSTR) {
        let device_id = unsafe { raw_id.to_string().ok() }.filter(|s| !s.trim().is_empty());
        let _ = self.raw_tx.send(AudioDeviceChangeEvent {
            direction,
            kind,
            device_id,
        });
    }

    fn emit_both_directions(&self, kind: AudioDeviceChangeKind, raw_id: &PCWSTR) {
        self.emit(AudioDeviceDirection::Output, kind, raw_id);
        self.emit(AudioDeviceDirection::Input, kind, raw_id);
    }
}

impl IMMNotificationClient_Impl for NotificationClient_Impl {
    fn OnDeviceStateChanged(
        &self,
        pwstrdeviceid: &PCWSTR,
        _dwnewstate: DEVICE_STATE,
    ) -> WinResult<()> {
        self.emit_both_directions(AudioDeviceChangeKind::DevicesChanged, pwstrdeviceid);
        Ok(())
    }

    fn OnDeviceAdded(&self, pwstrdeviceid: &PCWSTR) -> WinResult<()> {
        self.emit_both_directions(AudioDeviceChangeKind::DevicesChanged, pwstrdeviceid);
        Ok(())
    }

    fn OnDeviceRemoved(&self, pwstrdeviceid: &PCWSTR) -> WinResult<()> {
        self.emit_both_directions(AudioDeviceChangeKind::DevicesChanged, pwstrdeviceid);
        Ok(())
    }

    fn OnDefaultDeviceChanged(
        &self,
        flow: EDataFlow,
        role: ERole,
        pwstrdefaultdeviceid: &PCWSTR,
    ) -> WinResult<()> {
        if role != eCommunications && role != eConsole {
            return Ok(());
        }
        let direction = if flow == eRender {
            AudioDeviceDirection::Output
        } else if flow == eCapture {
            AudioDeviceDirection::Input
        } else {
            return Ok(());
        };
        self.emit(
            direction,
            AudioDeviceChangeKind::DefaultChanged,
            pwstrdefaultdeviceid,
        );
        Ok(())
    }

    fn OnPropertyValueChanged(&self, _pwstrdeviceid: &PCWSTR, _key: &PROPERTYKEY) -> WinResult<()> {
        Ok(())
    }
}

#[implement(IAudioSessionEvents)]
struct SessionEventsClient {
    direction: AudioDeviceDirection,
    raw_tx: mpsc::Sender<AudioDeviceChangeEvent>,
}

impl IAudioSessionEvents_Impl for SessionEventsClient_Impl {
    fn OnDisplayNameChanged(
        &self,
        _newdisplayname: &PCWSTR,
        _eventcontext: *const GUID,
    ) -> WinResult<()> {
        Ok(())
    }

    fn OnIconPathChanged(
        &self,
        _newiconpath: &PCWSTR,
        _eventcontext: *const GUID,
    ) -> WinResult<()> {
        Ok(())
    }

    fn OnSimpleVolumeChanged(
        &self,
        _newvolume: f32,
        _newmute: BOOL,
        _eventcontext: *const GUID,
    ) -> WinResult<()> {
        Ok(())
    }

    fn OnChannelVolumeChanged(
        &self,
        _channelcount: u32,
        _newchannelvolumearray: *const f32,
        _changedchannel: u32,
        _eventcontext: *const GUID,
    ) -> WinResult<()> {
        Ok(())
    }

    fn OnGroupingParamChanged(
        &self,
        _newgroupingparam: *const GUID,
        _eventcontext: *const GUID,
    ) -> WinResult<()> {
        Ok(())
    }

    fn OnStateChanged(&self, _newstate: AudioSessionState) -> WinResult<()> {
        Ok(())
    }

    fn OnSessionDisconnected(
        &self,
        disconnectreason: AudioSessionDisconnectReason,
    ) -> WinResult<()> {
        let is_audio_route_change = disconnectreason == DisconnectReasonDeviceRemoval
            || disconnectreason == DisconnectReasonFormatChanged
            || disconnectreason == DisconnectReasonServerShutdown
            || disconnectreason == DisconnectReasonExclusiveModeOverride;
        if is_audio_route_change {
            let _ = self.raw_tx.send(AudioDeviceChangeEvent {
                direction: self.direction,
                kind: AudioDeviceChangeKind::DeviceDisconnected,
                device_id: None,
            });
        }
        Ok(())
    }
}

fn register_session_listener(
    enumerator: &IMMDeviceEnumerator,
    flow: EDataFlow,
    direction: AudioDeviceDirection,
    raw_tx: mpsc::Sender<AudioDeviceChangeEvent>,
) -> Option<(IAudioSessionControl, IAudioSessionEvents)> {
    let device = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(flow, eCommunications)
            .or_else(|_| enumerator.GetDefaultAudioEndpoint(flow, eConsole))
    }
    .ok()?;
    let manager: IAudioSessionManager = unsafe { device.Activate(CLSCTX_ALL, None) }.ok()?;
    let control = unsafe { manager.GetAudioSessionControl(None, 0) }.ok()?;
    let events: IAudioSessionEvents = SessionEventsClient { direction, raw_tx }.into();
    unsafe { control.RegisterAudioSessionNotification(&events) }.ok()?;
    Some((control, events))
}

/// Starts the Windows WASAPI audio device / default endpoint / session disconnect watcher.
pub fn start_audio_device_watcher() -> Result<AudioDeviceWatcherHandle, MediaError> {
    let (event_tx, event_rx) = flume::bounded(AUDIO_DEVICE_WATCH_CHANNEL_CAPACITY);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_thread = Arc::clone(&stop_flag);

    let join_handle = thread::Builder::new()
        .name("ratrix-wasapi-devwatch".to_owned())
        .spawn(move || {
            run_windows_device_watch_loop(stop_flag_thread, event_tx);
        })
        .map_err(|err| {
            MediaError::Backend(format!(
                "failed to spawn ratrix-wasapi-devwatch thread: {err}"
            ))
        })?;

    Ok(AudioDeviceWatcherHandle::new(
        event_rx,
        Box::new(move || {
            stop_flag.store(true, Ordering::Release);
        }),
        join_handle,
    ))
}

fn run_windows_device_watch_loop(
    stop_flag: Arc<AtomicBool>,
    event_tx: flume::Sender<AudioDeviceChangeEvent>,
) {
    let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let should_uninit = hr == S_OK || hr == S_FALSE;
    if !should_uninit && hr != RPC_E_CHANGED_MODE {
        tracing::warn!(?hr, "ratrix-wasapi-devwatch: CoInitializeEx failed");
        return;
    }

    let enumerator: IMMDeviceEnumerator =
        match unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) } {
            Ok(e) => e,
            Err(err) => {
                tracing::warn!(%err, "ratrix-wasapi-devwatch: failed to create MMDeviceEnumerator");
                if should_uninit {
                    unsafe { CoUninitialize() };
                }
                return;
            }
        };

    let (raw_tx, raw_rx) = mpsc::channel::<AudioDeviceChangeEvent>();
    let notification_client: IMMNotificationClient = NotificationClient {
        raw_tx: raw_tx.clone(),
    }
    .into();

    if let Err(err) =
        unsafe { enumerator.RegisterEndpointNotificationCallback(&notification_client) }
    {
        tracing::warn!(
            %err,
            "ratrix-wasapi-devwatch: RegisterEndpointNotificationCallback failed"
        );
        if should_uninit {
            unsafe { CoUninitialize() };
        }
        return;
    }

    let mut session_listeners = Vec::new();
    if let Some(pair) = register_session_listener(
        &enumerator,
        eRender,
        AudioDeviceDirection::Output,
        raw_tx.clone(),
    ) {
        session_listeners.push(pair);
    }
    if let Some(pair) =
        register_session_listener(&enumerator, eCapture, AudioDeviceDirection::Input, raw_tx)
    {
        session_listeners.push(pair);
    }

    tracing::info!(
        session_listeners = session_listeners.len(),
        "ratrix-wasapi-devwatch: listening for WASAPI audio device/default changes"
    );

    let mut debouncer = AudioDeviceEventDebouncer::new(AUDIO_DEVICE_DEBOUNCE_WINDOW);
    while !stop_flag.load(Ordering::Acquire) {
        match raw_rx.recv_timeout(POLL_INTERVAL) {
            Ok(ev) => {
                debouncer.record(ev, Instant::now());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        for ready in debouncer.flush_ready(Instant::now()) {
            let _ = event_tx.try_send(ready);
        }
    }

    for (control, events) in session_listeners {
        let _ = unsafe { control.UnregisterAudioSessionNotification(&events) };
    }
    let _ = unsafe { enumerator.UnregisterEndpointNotificationCallback(&notification_client) };
    if should_uninit {
        unsafe { CoUninitialize() };
    }
    tracing::info!("ratrix-wasapi-devwatch: exited cleanly");
}
