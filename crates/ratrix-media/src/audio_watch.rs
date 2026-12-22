#![forbid(unsafe_code)]

//! Cross-platform audio device / default endpoint / driver change events and debouncer.
//!
//! Platform backends (`linux::audio_watch` via PipeWire `default` metadata + registry, and
//! `windows::audio_watch` via `IMMNotificationClient` + `IAudioSessionEvents`) run on dedicated
//! OS threads and emit debounced [`AudioDeviceChangeEvent`] values over a bounded `flume`
//! channel. Keeping the debounce state machine pure allows deterministic unit tests across both
//! platforms.

use std::{
    collections::HashMap,
    thread::JoinHandle,
    time::{Duration, Instant},
};

use crate::hardware::AudioDeviceDirection;

/// Default burst-coalescing window covering Windows' 3× `OnDefaultDeviceChanged` role burst and
/// Linux PipeWire daemon restart churn.
pub const AUDIO_DEVICE_DEBOUNCE_WINDOW: Duration = Duration::from_millis(400);

/// Bounded capacity for the watcher → host event channel.
pub const AUDIO_DEVICE_WATCH_CHANNEL_CAPACITY: usize = 32;

/// Classification of an OS-level audio endpoint change notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AudioDeviceChangeKind {
    /// The OS default sink/source changed (or was restored after a driver restart).
    DefaultChanged,
    /// An audio device was added, removed, or changed enabled/unplugged state.
    DevicesChanged,
    /// An active audio session disconnected (e.g., device removal or format change).
    DeviceDisconnected,
}

/// Debounced audio device change notification emitted by a platform watcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioDeviceChangeEvent {
    pub direction: AudioDeviceDirection,
    pub kind: AudioDeviceChangeKind,
    /// Best-effort OS identifier or friendly name (e.g. PipeWire `node.description` / `node.name`
    /// or Windows MMDevice ID / friendly name), when known.
    pub device_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct DebounceKey {
    direction: AudioDeviceDirection,
    device_key: String,
}

#[derive(Debug, Clone)]
struct PendingDebounce {
    event: AudioDeviceChangeEvent,
    last_seen: Instant,
}

/// Coalesces rapid bursts of OS audio notifications per `(direction, device_key)` within
/// `debounce_window` (default: [`AUDIO_DEVICE_DEBOUNCE_WINDOW`] = 400 ms).
///
/// Later events for the same `(direction, device_key)` within the window reset the deadline and
/// keep the highest-urgency [`AudioDeviceChangeKind`] (`DeviceDisconnected` > `DefaultChanged` >
/// `DevicesChanged`) along with the latest `device_id` when present.
#[derive(Debug, Clone)]
pub struct AudioDeviceEventDebouncer {
    debounce_window: Duration,
    pending: HashMap<DebounceKey, PendingDebounce>,
}

impl Default for AudioDeviceEventDebouncer {
    fn default() -> Self {
        Self::new(AUDIO_DEVICE_DEBOUNCE_WINDOW)
    }
}

impl AudioDeviceEventDebouncer {
    pub fn new(debounce_window: Duration) -> Self {
        Self {
            debounce_window,
            pending: HashMap::new(),
        }
    }

    #[inline]
    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Records a raw OS notification at timestamp `now`.
    pub fn record(&mut self, event: AudioDeviceChangeEvent, now: Instant) {
        let key = DebounceKey {
            direction: event.direction,
            device_key: event
                .device_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("*")
                .to_ascii_lowercase(),
        };

        if let Some(existing) = self.pending.get_mut(&key) {
            existing.last_seen = now;
            if kind_priority(event.kind) >= kind_priority(existing.event.kind) {
                existing.event.kind = event.kind;
            }
            if event.device_id.is_some() {
                existing.event.device_id = event.device_id;
            }
        } else {
            self.pending.insert(
                key,
                PendingDebounce {
                    event,
                    last_seen: now,
                },
            );
        }
    }

    /// Drains all entries whose quiet period has reached `debounce_window` as of `now`.
    pub fn flush_ready(&mut self, now: Instant) -> Vec<AudioDeviceChangeEvent> {
        let mut ready = Vec::new();
        let window = self.debounce_window;
        self.pending.retain(|_, entry| {
            if now.saturating_duration_since(entry.last_seen) >= window {
                ready.push(entry.event.clone());
                false
            } else {
                true
            }
        });
        ready
    }

    /// Duration until the earliest pending entry becomes ready, or `None` if empty.
    pub fn next_deadline_in(&self, now: Instant) -> Option<Duration> {
        self.pending
            .values()
            .map(|entry| {
                let elapsed = now.saturating_duration_since(entry.last_seen);
                self.debounce_window.saturating_sub(elapsed)
            })
            .min()
    }
}

#[inline]
const fn kind_priority(kind: AudioDeviceChangeKind) -> u8 {
    match kind {
        AudioDeviceChangeKind::DevicesChanged => 1,
        AudioDeviceChangeKind::DefaultChanged => 2,
        AudioDeviceChangeKind::DeviceDisconnected => 3,
    }
}

/// Owned handle to a running background audio device watcher thread.
///
/// Signals stop and performs a non-blocking/best-effort cleanup on drop so threads never leak on
/// shutdown.
pub struct AudioDeviceWatcherHandle {
    events_rx: flume::Receiver<AudioDeviceChangeEvent>,
    stop_fn: Option<Box<dyn FnOnce() + Send>>,
    join_handle: Option<JoinHandle<()>>,
}

impl AudioDeviceWatcherHandle {
    pub fn new(
        events_rx: flume::Receiver<AudioDeviceChangeEvent>,
        stop_fn: Box<dyn FnOnce() + Send>,
        join_handle: JoinHandle<()>,
    ) -> Self {
        Self {
            events_rx,
            stop_fn: Some(stop_fn),
            join_handle: Some(join_handle),
        }
    }

    /// Receiver of debounced audio device change notifications.
    pub fn receiver(&self) -> flume::Receiver<AudioDeviceChangeEvent> {
        self.events_rx.clone()
    }

    /// Signals the watcher thread to exit and joins it.
    pub fn stop(&mut self) {
        if let Some(stop_fn) = self.stop_fn.take() {
            stop_fn();
        }
        if let Some(handle) = self.join_handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioDeviceWatcherHandle {
    fn drop(&mut self) {
        if let Some(stop_fn) = self.stop_fn.take() {
            stop_fn();
        }
        // Detach on drop rather than risking a deadlock if dropped from a loop callback; explicit
        // `stop()` joins deterministically during shutdown.
        let _ = self.join_handle.take();
    }
}

/// Returns the 1-based reconnect attempt to use after a lost PipeWire connection. A connection
/// that was healthy starts a fresh budget instead of inheriting earlier failures.
pub fn next_reconnect_attempt(previous_attempt: usize, was_healthy: bool) -> usize {
    if was_healthy {
        1
    } else {
        previous_attempt.saturating_add(1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reconnect_attempt_restarts_after_a_healthy_connection() {
        // Consecutive failures keep climbing the backoff schedule.
        assert_eq!(next_reconnect_attempt(0, false), 1);
        assert_eq!(next_reconnect_attempt(1, false), 2);
        assert_eq!(next_reconnect_attempt(7, false), 8);
        // A connection that became healthy gets the full budget back, even after 8 attempts.
        assert_eq!(next_reconnect_attempt(8, true), 1);
        assert_eq!(next_reconnect_attempt(3, true), 1);
    }

    #[test]
    fn debouncer_coalesces_400ms_burst_per_direction_and_device() {
        let base = Instant::now();
        let mut debouncer = AudioDeviceEventDebouncer::default();

        // Simulate Windows firing OnDefaultDeviceChanged 3x across eConsole/eMultimedia/eCommunications.
        for offset_ms in [0u64, 15, 40] {
            debouncer.record(
                AudioDeviceChangeEvent {
                    direction: AudioDeviceDirection::Output,
                    kind: AudioDeviceChangeKind::DefaultChanged,
                    device_id: Some("Headset".to_owned()),
                },
                base + Duration::from_millis(offset_ms),
            );
        }

        // Different direction stays distinct.
        debouncer.record(
            AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Input,
                kind: AudioDeviceChangeKind::DevicesChanged,
                device_id: Some("Mic".to_owned()),
            },
            base + Duration::from_millis(10),
        );

        // Before 400 ms after last event, nothing flushes.
        assert!(debouncer
            .flush_ready(base + Duration::from_millis(405))
            .is_empty());

        // At 410 ms, Input ("Mic") flushes while Output ("Headset", last seen at 40 ms) waits.
        let ready = debouncer.flush_ready(base + Duration::from_millis(410));
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].direction, AudioDeviceDirection::Input);
        assert_eq!(ready[0].device_id.as_deref(), Some("Mic"));

        // At 440 ms, the 3x Output burst emits a single coalesced event.
        let ready = debouncer.flush_ready(base + Duration::from_millis(440));
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].direction, AudioDeviceDirection::Output);
        assert_eq!(ready[0].kind, AudioDeviceChangeKind::DefaultChanged);
        assert_eq!(ready[0].device_id.as_deref(), Some("Headset"));
        assert!(debouncer.is_empty());
    }

    #[test]
    fn debouncer_escalates_kind_priority_and_respects_distinct_devices() {
        let base = Instant::now();
        let mut debouncer = AudioDeviceEventDebouncer::new(Duration::from_millis(400));

        debouncer.record(
            AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DevicesChanged,
                device_id: Some("DAC-1".to_owned()),
            },
            base,
        );
        debouncer.record(
            AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DeviceDisconnected,
                device_id: Some("DAC-1".to_owned()),
            },
            base + Duration::from_millis(100),
        );
        debouncer.record(
            AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Output,
                kind: AudioDeviceChangeKind::DevicesChanged,
                device_id: Some("DAC-2".to_owned()),
            },
            base + Duration::from_millis(100),
        );

        let ready = debouncer.flush_ready(base + Duration::from_millis(500));
        assert_eq!(ready.len(), 2);
        let dac1 = ready
            .iter()
            .find(|e| e.device_id.as_deref() == Some("DAC-1"))
            .unwrap();
        assert_eq!(dac1.kind, AudioDeviceChangeKind::DeviceDisconnected);
        let dac2 = ready
            .iter()
            .find(|e| e.device_id.as_deref() == Some("DAC-2"))
            .unwrap();
        assert_eq!(dac2.kind, AudioDeviceChangeKind::DevicesChanged);
    }

    #[test]
    fn debouncer_next_deadline_tracks_remaining_window() {
        let base = Instant::now();
        let mut debouncer = AudioDeviceEventDebouncer::new(Duration::from_millis(400));
        assert_eq!(debouncer.next_deadline_in(base), None);

        debouncer.record(
            AudioDeviceChangeEvent {
                direction: AudioDeviceDirection::Input,
                kind: AudioDeviceChangeKind::DefaultChanged,
                device_id: None,
            },
            base,
        );
        assert_eq!(
            debouncer.next_deadline_in(base + Duration::from_millis(150)),
            Some(Duration::from_millis(250))
        );
        assert_eq!(
            debouncer.next_deadline_in(base + Duration::from_millis(500)),
            Some(Duration::ZERO)
        );
    }
}
