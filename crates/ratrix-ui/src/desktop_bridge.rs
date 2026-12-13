//! Platform-agnostic System Tray & Desktop Notification channel boundary for `ratrix-ui`.
//!
//! Zero `tokio` and zero OS-specific tray/notification dependencies live inside `ratrix-ui`.
//! The thin `ratrix` binary spawns platform backends on Linux (`ksni` + `notify-rust`) and
//! Windows (`tray-icon` + `notify-rust`) and communicates exclusively via bounded `flume` channels.

use std::{any::Any, path::PathBuf, sync::Arc};

pub const DESKTOP_CHANNEL_CAPACITY: usize = 64;

/// Opaque main-thread tray guard initializer (used on Windows to register `Shell_NotifyIconW`
/// directly on GPUI's Win32 message pump without `tokio` or `unsafe` in workspace crates).
pub type ForegroundTrayInit = Box<dyn FnOnce() -> Option<Box<dyn Any>>>;

/// Commands dispatched from foreground GPUI coordinator to the OS desktop host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopCommand {
    UpdateTray {
        tooltip: String,
        unread_count: u32,
        window_visible: bool,
        logged_in: bool,
    },
    SendNotification {
        room_id: String,
        room_name: String,
        sender: String,
        summary: String,
    },
    SaveAttachmentToFile {
        path: PathBuf,
        filename: String,
        data: Arc<[u8]>,
    },
    ReadSpaceAvatarFile {
        space_id: String,
        path: PathBuf,
    },
    PlayAudioAttachment {
        room_id: String,
        event_id: String,
        filename: String,
        mime_type: String,
        data: Arc<[u8]>,
    },
    TogglePauseAudioAttachment,
    StopAudioAttachment,
    Shutdown,
}

/// Events emitted by the OS tray & desktop media host back into GPUI's foreground coordinator.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopEvent {
    ShowWindow,
    ToggleWindow,
    QuitRequested,
    AttachmentSaved {
        filename: String,
        path_display: String,
    },
    AttachmentSaveFailed {
        filename: String,
        reason: String,
    },
    SpaceAvatarFileLoaded {
        space_id: String,
        data: Vec<u8>,
        mime_type: String,
    },
    SpaceAvatarFileReadFailed {
        space_id: String,
        reason: String,
    },
    AudioPlaybackProgress {
        room_id: String,
        event_id: String,
        is_playing: bool,
        position_ms: u64,
        duration_ms: u64,
    },
    AudioPlaybackFinished {
        room_id: String,
        event_id: String,
        error: Option<String>,
    },
}

/// Foreground GPUI handle for communicating with the OS tray & notification host.
#[derive(Clone)]
pub struct DesktopBridge {
    pub cmd_tx: flume::Sender<DesktopCommand>,
    pub evt_rx: flume::Receiver<DesktopEvent>,
    pub tray_available: bool,
}

impl DesktopBridge {
    /// Non-blocking dispatch suitable for GPUI callbacks.
    pub fn send(&self, cmd: DesktopCommand) {
        if let Err(err) = self.cmd_tx.try_send(cmd) {
            tracing::debug!(?err, "Dropped DesktopCommand (channel full or closed)");
        }
    }

    /// Creates a disconnected no-op bridge for standalone tests.
    pub fn noop() -> Self {
        let (bridge, _endpoints) = create_desktop_bridge(false);
        bridge
    }
}

/// Background worker endpoints consumed by the platform tray/notification host in `crates/ratrix`.
pub struct DesktopWorkerEndpoints {
    pub cmd_rx: flume::Receiver<DesktopCommand>,
    pub evt_tx: flume::Sender<DesktopEvent>,
}

/// Creates a bounded `DesktopBridge` / `DesktopWorkerEndpoints` pair.
pub fn create_desktop_bridge(tray_available: bool) -> (DesktopBridge, DesktopWorkerEndpoints) {
    let (cmd_tx, cmd_rx) = flume::bounded(DESKTOP_CHANNEL_CAPACITY);
    let (evt_tx, evt_rx) = flume::bounded(DESKTOP_CHANNEL_CAPACITY);
    (
        DesktopBridge {
            cmd_tx,
            evt_rx,
            tray_available,
        },
        DesktopWorkerEndpoints { cmd_rx, evt_tx },
    )
}

/// Pure policy deciding whether closing the last GPUI window keeps the app alive in the tray.
#[inline]
pub fn should_keep_alive_on_window_close(
    minimize_to_tray_on_close: bool,
    tray_available: bool,
    quitting: bool,
) -> bool {
    !quitting && minimize_to_tray_on_close && tray_available
}

/// Pure policy gating native OS desktop notifications against window focus and active room.
#[inline]
pub fn should_emit_desktop_notification(
    notifications_enabled: bool,
    window_open_and_active: bool,
    active_room_id: &str,
    incoming_room_id: &str,
) -> bool {
    if !notifications_enabled {
        return false;
    }
    if window_open_and_active && active_room_id == incoming_room_id {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::{should_emit_desktop_notification, should_keep_alive_on_window_close};

    #[test]
    fn window_close_policy_never_strands_process_without_tray() {
        assert!(!should_keep_alive_on_window_close(false, true, false));
        assert!(!should_keep_alive_on_window_close(true, false, false));
        assert!(!should_keep_alive_on_window_close(true, true, true));
        assert!(should_keep_alive_on_window_close(true, true, false));
    }

    #[test]
    fn notification_policy_suppresses_only_when_focused_on_same_room() {
        assert!(!should_emit_desktop_notification(false, false, "!a", "!b"));
        assert!(!should_emit_desktop_notification(true, true, "!a", "!a"));
        assert!(should_emit_desktop_notification(true, true, "!a", "!b"));
        assert!(should_emit_desktop_notification(true, false, "!a", "!a"));
    }
}
