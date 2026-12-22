#![forbid(unsafe_code)]

//! Linux PipeWire audio device and default sink/source change watcher (`ratrix-pw-devwatch`).
//!
//! Uses only `pipewire` `0.10` (`v0_3_44`) APIs compatible with stock Ubuntu 22.04
//! `libpipewire-0.3.so.0` (`0.3.48`): binds the `"default"` `Metadata` object to observe
//! `default.audio.sink` / `default.audio.source` and listens to registry `global` /
//! `global_remove` for `Audio/Sink` and `Audio/Source` nodes.

use std::{
    cell::RefCell,
    collections::HashMap,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};

use pipewire as pw;
use pw::{
    context::ContextRc,
    main_loop::MainLoopRc,
    metadata::{Metadata, MetadataListener},
    types::ObjectType,
};

use crate::{
    audio_watch::{
        next_reconnect_attempt, AudioDeviceChangeEvent, AudioDeviceChangeKind,
        AudioDeviceEventDebouncer, AudioDeviceWatcherHandle, AUDIO_DEVICE_DEBOUNCE_WINDOW,
        AUDIO_DEVICE_WATCH_CHANNEL_CAPACITY,
    },
    error::MediaError,
    hardware::AudioDeviceDirection,
    linux::pipewire_capture::ensure_pipewire_init,
};

const FLUSH_TICK_INTERVAL: Duration = Duration::from_millis(100);
const RECONNECT_BASE_DELAY_MS: u64 = 250;
const RECONNECT_MAX_DELAY_MS: u64 = 5_000;
const RECONNECT_MAX_ATTEMPTS: usize = 8;

enum WatchControl {
    Stop,
}

#[derive(Debug, Clone)]
struct TrackedAudioNode {
    direction: AudioDeviceDirection,
    node_name: String,
    display_name: String,
}

#[derive(Default)]
struct WatcherState {
    nodes_by_global_id: HashMap<u32, TrackedAudioNode>,
    display_by_node_name: HashMap<String, String>,
    metadata_proxies: Vec<(Metadata, MetadataListener)>,
    last_default_sink: Option<String>,
    last_default_source: Option<String>,
    initial_sync_done: bool,
    debouncer: AudioDeviceEventDebouncer,
}

impl WatcherState {
    fn new() -> Self {
        Self {
            debouncer: AudioDeviceEventDebouncer::new(AUDIO_DEVICE_DEBOUNCE_WINDOW),
            ..Self::default()
        }
    }

    fn resolve_display_name(&self, node_name: &str) -> String {
        self.display_by_node_name
            .get(node_name)
            .cloned()
            .unwrap_or_else(|| node_name.to_owned())
    }

    fn handle_metadata_property(
        &mut self,
        key: Option<&str>,
        value: Option<&str>,
        now: Instant,
    ) -> bool {
        let (direction, is_sink) = match key {
            Some("default.audio.sink") => (AudioDeviceDirection::Output, true),
            Some("default.audio.source") => (AudioDeviceDirection::Input, false),
            _ => return false,
        };
        let Some(node_name) = value.and_then(parse_pipewire_default_metadata_name) else {
            return false;
        };

        let slot = if is_sink {
            &mut self.last_default_sink
        } else {
            &mut self.last_default_source
        };
        let was_unset = slot.is_none();
        if slot.as_deref() == Some(node_name.as_str()) {
            return false;
        }
        *slot = Some(node_name.clone());

        // Skip emitting synthetic change events for the initial metadata dump during startup
        // (or the very first baseline observation if WirePlumber delivers metadata after sync).
        if !self.initial_sync_done || was_unset {
            return false;
        }

        let display_name = self.resolve_display_name(&node_name);
        self.debouncer.record(
            AudioDeviceChangeEvent {
                direction,
                kind: AudioDeviceChangeKind::DefaultChanged,
                device_id: Some(display_name),
            },
            now,
        );
        true
    }
}

/// Parses PipeWire `"default"` metadata JSON payloads such as
/// `{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}` without pulling a JSON crate into
/// `ratrix-media`.
pub(crate) fn parse_pipewire_default_metadata_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if !trimmed.starts_with('{') {
        return Some(trimmed.to_owned());
    }

    let key_pos = trimmed.find("\"name\"")?;
    let after_key = &trimmed[key_pos + "\"name\"".len()..];
    let colon_pos = after_key.find(':')?;
    let after_colon = after_key[colon_pos + 1..].trim_start();
    let rest = after_colon.strip_prefix('"')?;

    let mut out = String::new();
    let mut chars = rest.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '"' => return (!out.trim().is_empty()).then_some(out),
            '\\' => match chars.next() {
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some('/') => out.push('/'),
                Some(other) => out.push(other),
                None => return None,
            },
            _ => out.push(ch),
        }
    }
    None
}

fn node_direction_from_media_class(media_class: &str) -> Option<AudioDeviceDirection> {
    match media_class {
        "Audio/Sink" => Some(AudioDeviceDirection::Output),
        "Audio/Source" | "Audio/Source/Virtual" => Some(AudioDeviceDirection::Input),
        _ => None,
    }
}

/// Starts the Linux PipeWire audio device/default watcher on a dedicated OS thread.
pub fn start_audio_device_watcher() -> Result<AudioDeviceWatcherHandle, MediaError> {
    ensure_pipewire_init();

    let (event_tx, event_rx) = flume::bounded(AUDIO_DEVICE_WATCH_CHANNEL_CAPACITY);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_thread = Arc::clone(&stop_flag);
    let active_ctrl: Arc<Mutex<Option<pw::channel::Sender<WatchControl>>>> =
        Arc::new(Mutex::new(None));
    let active_ctrl_stop = Arc::clone(&active_ctrl);

    let join_handle = thread::Builder::new()
        .name("ratrix-pw-devwatch".to_owned())
        .spawn(move || {
            run_pipewire_device_watch_supervisor(stop_flag_thread, active_ctrl, event_tx);
        })
        .map_err(|err| {
            MediaError::Backend(format!("failed to spawn ratrix-pw-devwatch thread: {err}"))
        })?;

    Ok(AudioDeviceWatcherHandle::new(
        event_rx,
        Box::new(move || {
            stop_flag.store(true, Ordering::Release);
            if let Some(tx) = active_ctrl_stop
                .lock()
                .ok()
                .and_then(|mut guard| guard.take())
            {
                let _ = tx.send(WatchControl::Stop);
            }
        }),
        join_handle,
    ))
}

fn sleep_interruptible(stop_flag: &AtomicBool, total: Duration) -> bool {
    let deadline = Instant::now() + total;
    while !stop_flag.load(Ordering::Acquire) {
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(50)));
    }
    false
}

fn run_pipewire_device_watch_supervisor(
    stop_flag: Arc<AtomicBool>,
    active_ctrl: Arc<Mutex<Option<pw::channel::Sender<WatchControl>>>>,
    event_tx: flume::Sender<AudioDeviceChangeEvent>,
) {
    let mut attempt = 0usize;
    while !stop_flag.load(Ordering::Acquire) {
        let (ctrl_tx, ctrl_rx) = pw::channel::channel::<WatchControl>();
        if let Ok(mut guard) = active_ctrl.lock() {
            *guard = Some(ctrl_tx);
        }
        let WatchLoopExit {
            disconnected,
            synced,
        } = run_pipewire_device_watch_loop(Arc::clone(&stop_flag), ctrl_rx, event_tx.clone());
        if let Ok(mut guard) = active_ctrl.lock() {
            guard.take();
        }
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        if !disconnected {
            break;
        }
        // A session that completed its initial sync was a clean connection: start a new budget.
        attempt = next_reconnect_attempt(attempt, synced);
        if attempt > RECONNECT_MAX_ATTEMPTS {
            tracing::warn!(
                attempts = RECONNECT_MAX_ATTEMPTS,
                "ratrix-pw-devwatch: PipeWire remained unavailable; stopping watcher"
            );
            break;
        }
        let delay_ms = (RECONNECT_BASE_DELAY_MS.saturating_mul(1u64 << (attempt - 1).min(16)))
            .min(RECONNECT_MAX_DELAY_MS);
        tracing::warn!(
            attempt,
            delay_ms,
            "ratrix-pw-devwatch: PipeWire disconnected; reconnecting with backoff"
        );
        if !sleep_interruptible(&stop_flag, Duration::from_millis(delay_ms)) {
            break;
        }
    }
    tracing::info!("ratrix-pw-devwatch: exited cleanly");
}

/// How one watcher session ended.
struct WatchLoopExit {
    /// The daemon connection was lost (or never made), so reconnecting is worthwhile.
    disconnected: bool,
    /// The initial registry/metadata sync completed during this session.
    synced: bool,
}

impl WatchLoopExit {
    const fn unsynced(disconnected: bool) -> Self {
        Self {
            disconnected,
            synced: false,
        }
    }
}

fn run_pipewire_device_watch_loop(
    stop_flag: Arc<AtomicBool>,
    ctrl_rx: pw::channel::Receiver<WatchControl>,
    event_tx: flume::Sender<AudioDeviceChangeEvent>,
) -> WatchLoopExit {
    let Ok(mainloop) = MainLoopRc::new(None) else {
        tracing::warn!("ratrix-pw-devwatch: failed to create PipeWire MainLoop");
        return WatchLoopExit::unsynced(false);
    };
    let Ok(context) = ContextRc::new(&mainloop, None) else {
        tracing::warn!("ratrix-pw-devwatch: failed to create PipeWire Context");
        return WatchLoopExit::unsynced(false);
    };
    let Ok(core) = context.connect_rc(None) else {
        tracing::warn!("ratrix-pw-devwatch: failed to connect to PipeWire daemon");
        return WatchLoopExit::unsynced(true);
    };
    let Ok(registry) = core.get_registry_rc() else {
        tracing::warn!("ratrix-pw-devwatch: failed to acquire PipeWire registry");
        return WatchLoopExit::unsynced(true);
    };

    let state = Rc::new(RefCell::new(WatcherState::new()));
    let disconnected = Rc::new(AtomicBool::new(false));

    // Quit cleanly when `AudioDeviceWatcherHandle::stop()` / `drop()` fires.
    let ml_ctrl = mainloop.clone();
    let _ctrl_attached = ctrl_rx.attach(mainloop.loop_(), move |msg| match msg {
        WatchControl::Stop => ml_ctrl.quit(),
    });

    // Periodically flush expired 400 ms debounce entries and check stop_flag.
    let state_timer = Rc::clone(&state);
    let tx_timer = event_tx.clone();
    let ml_timer = mainloop.clone();
    let stop_flag_timer = Arc::clone(&stop_flag);
    let flush_timer = mainloop.loop_().add_timer(move |_| {
        if stop_flag_timer.load(Ordering::Acquire) {
            ml_timer.quit();
            return;
        }
        let ready = state_timer
            .borrow_mut()
            .debouncer
            .flush_ready(Instant::now());
        for ev in ready {
            let _ = tx_timer.try_send(ev);
        }
    });
    let _ = flush_timer.update_timer(Some(FLUSH_TICK_INTERVAL), Some(FLUSH_TICK_INTERVAL));

    // Mark initial registry/metadata burst complete only after the initial sync — and, when the
    // `"default"` Metadata object is bound during registry enumeration, after a follow-up sync
    // that flushes its initial property dump.
    let initial_sync_seq = Rc::new(std::cell::Cell::new(None));
    let initial_sync_done_seq = Rc::clone(&initial_sync_seq);
    let state_sync = Rc::clone(&state);
    let disconnected_err = Rc::clone(&disconnected);
    let ml_core_err = mainloop.clone();
    let _core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if Some(seq) == initial_sync_done_seq.get() && id == pw::core::PW_ID_CORE {
                state_sync.borrow_mut().initial_sync_done = true;
            }
        })
        .error(move |id, seq, res, message| {
            tracing::warn!(
                object_id = id,
                seq,
                res,
                message,
                "ratrix-pw-devwatch: PipeWire core error"
            );
            if id == pw::core::PW_ID_CORE && matches!(res, -32 | -104 | -5) {
                disconnected_err.store(true, Ordering::Release);
                ml_core_err.quit();
            }
        })
        .register();

    let registry_for_bind = registry.clone();
    let core_for_sync = core.clone();
    let initial_sync_seq_bind = Rc::clone(&initial_sync_seq);
    let state_global = Rc::clone(&state);
    let state_remove = Rc::clone(&state);
    let _reg_listener = registry
        .add_listener_local()
        .global(move |global| match global.type_ {
            ObjectType::Metadata => {
                let Some(props) = global.props else {
                    return;
                };
                if props.get("metadata.name") != Some("default") {
                    return;
                }
                let Ok(metadata) = registry_for_bind.bind::<Metadata, _>(global) else {
                    return;
                };
                let state_meta = Rc::clone(&state_global);
                let listener = metadata
                    .add_listener_local()
                    .property(move |_subject, key, _type_, value| {
                        state_meta.borrow_mut().handle_metadata_property(
                            key,
                            value,
                            Instant::now(),
                        );
                        0
                    })
                    .register();
                state_global
                    .borrow_mut()
                    .metadata_proxies
                    .push((metadata, listener));
                if !state_global.borrow().initial_sync_done {
                    if let Ok(seq) = core_for_sync.sync(0) {
                        initial_sync_seq_bind.set(Some(seq));
                    }
                }
            }
            ObjectType::Node => {
                let Some(props) = global.props else {
                    return;
                };
                let Some(media_class) = props.get(*pw::keys::MEDIA_CLASS) else {
                    return;
                };
                let Some(direction) = node_direction_from_media_class(media_class) else {
                    return;
                };
                let Some(node_name) = props.get(*pw::keys::NODE_NAME) else {
                    return;
                };
                let display_name = props
                    .get(*pw::keys::NODE_DESCRIPTION)
                    .or_else(|| props.get(*pw::keys::NODE_NICK))
                    .unwrap_or(node_name)
                    .to_owned();

                let mut st = state_global.borrow_mut();
                st.display_by_node_name
                    .insert(node_name.to_owned(), display_name.clone());
                st.nodes_by_global_id.insert(
                    global.id,
                    TrackedAudioNode {
                        direction,
                        node_name: node_name.to_owned(),
                        display_name: display_name.clone(),
                    },
                );
                if st.initial_sync_done {
                    st.debouncer.record(
                        AudioDeviceChangeEvent {
                            direction,
                            kind: AudioDeviceChangeKind::DevicesChanged,
                            device_id: Some(display_name),
                        },
                        Instant::now(),
                    );
                }
            }
            _ => {}
        })
        .global_remove(move |id| {
            let mut st = state_remove.borrow_mut();
            if let Some(removed) = st.nodes_by_global_id.remove(&id) {
                st.display_by_node_name.remove(&removed.node_name);
                if st.initial_sync_done {
                    st.debouncer.record(
                        AudioDeviceChangeEvent {
                            direction: removed.direction,
                            kind: AudioDeviceChangeKind::DevicesChanged,
                            device_id: Some(removed.display_name),
                        },
                        Instant::now(),
                    );
                }
            }
        })
        .register();

    initial_sync_seq.set(core.sync(0).ok());

    tracing::info!("ratrix-pw-devwatch: listening for PipeWire audio device/default changes");
    mainloop.run();
    let synced = state.borrow().initial_sync_done;
    WatchLoopExit {
        disconnected: disconnected.load(Ordering::Acquire),
        synced,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pipewire_default_metadata_json_payloads() {
        assert_eq!(
            parse_pipewire_default_metadata_name(
                r#"{"name":"alsa_output.pci-0000_00_1f.3.analog-stereo"}"#
            )
            .as_deref(),
            Some("alsa_output.pci-0000_00_1f.3.analog-stereo")
        );
        assert_eq!(
            parse_pipewire_default_metadata_name(r#" { "name" : "easyeffects_sink" } "#).as_deref(),
            Some("easyeffects_sink")
        );
        assert_eq!(
            parse_pipewire_default_metadata_name(r#"{"name":"escaped\"mic"}"#).as_deref(),
            Some("escaped\"mic")
        );
        assert_eq!(parse_pipewire_default_metadata_name("{}"), None);
        assert_eq!(parse_pipewire_default_metadata_name("   "), None);
    }

    #[test]
    fn watcher_state_maps_node_name_and_skips_initial_sync_noise() {
        let mut state = WatcherState::new();
        let t0 = Instant::now();

        state.display_by_node_name.insert(
            "alsa_output.usb-headset".to_owned(),
            "USB Headset Stereo".to_owned(),
        );
        assert!(!state.handle_metadata_property(
            Some("default.audio.sink"),
            Some(r#"{"name":"alsa_output.usb-headset"}"#),
            t0
        ));
        assert!(state.debouncer.is_empty());

        state.initial_sync_done = true;
        // Repeating the same default does not emit a duplicate event.
        assert!(!state.handle_metadata_property(
            Some("default.audio.sink"),
            Some(r#"{"name":"alsa_output.usb-headset"}"#),
            t0 + Duration::from_millis(50)
        ));

        // Even if metadata arrives for the first time *after* initial_sync_done flips true,
        // seeding the baseline value silently must not emit a spurious DefaultChanged event.
        state.display_by_node_name.insert(
            "alsa_input.usb-mic".to_owned(),
            "USB Condenser Mic".to_owned(),
        );
        assert!(!state.handle_metadata_property(
            Some("default.audio.source"),
            Some(r#"{"name":"alsa_input.usb-mic"}"#),
            t0 + Duration::from_millis(60)
        ));
        assert!(state.debouncer.is_empty());

        // Subsequent real default microphone switch must emit DefaultChanged.
        state.display_by_node_name.insert(
            "alsa_input.headset-mic".to_owned(),
            "Headset Mic".to_owned(),
        );
        assert!(state.handle_metadata_property(
            Some("default.audio.source"),
            Some(r#"{"name":"alsa_input.headset-mic"}"#),
            t0 + Duration::from_millis(80)
        ));

        state.display_by_node_name.insert(
            "alsa_output.hdmi".to_owned(),
            "HDMI Display Audio".to_owned(),
        );
        assert!(state.handle_metadata_property(
            Some("default.audio.sink"),
            Some(r#"{"name":"alsa_output.hdmi"}"#),
            t0 + Duration::from_millis(100)
        ));
        let flushed = state.debouncer.flush_ready(t0 + Duration::from_millis(500));
        assert_eq!(flushed.len(), 2);
        assert!(flushed.iter().any(|e| {
            e.direction == AudioDeviceDirection::Input
                && e.kind == AudioDeviceChangeKind::DefaultChanged
                && e.device_id.as_deref() == Some("Headset Mic")
        }));
        assert!(flushed.iter().any(|e| {
            e.direction == AudioDeviceDirection::Output
                && e.kind == AudioDeviceChangeKind::DefaultChanged
                && e.device_id.as_deref() == Some("HDMI Display Audio")
        }));
    }
}
