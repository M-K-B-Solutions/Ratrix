//! Opt-in JSONL perf automation control protocol (`RATRIX_PERF_CONTROL_FILE`).
//!
//! Pure UI-side DTOs with zero `tokio`, `matrix-sdk`, `livekit`, `ratrix-rtc`, or OS crate
//! dependencies. The composition root (`crates/ratrix`) spawns a lightweight background tailer
//! only when `RATRIX_PERF_CONTROL_FILE` is set and forwards decoded [`PerfControlCommand`]s to
//! GPUI over a bounded `flume` channel.

use std::fmt;

use serde::{Deserialize, Serialize};

/// Bounded channel capacity between the background control-file tailer and the GPUI coordinator.
pub const PERF_CONTROL_CHANNEL_CAPACITY: usize = 64;

/// Default synthetic/automated screenshare width when omitted from JSON.
pub const DEFAULT_PERF_SCREENSHARE_WIDTH: u32 = 1920;

/// Default synthetic/automated screenshare height when omitted from JSON.
pub const DEFAULT_PERF_SCREENSHARE_HEIGHT: u32 = 1080;

/// Default synthetic/automated screenshare frame rate when omitted from JSON.
pub const DEFAULT_PERF_SCREENSHARE_FPS: u32 = 60;

#[inline]
const fn default_screenshare_width() -> u32 {
    DEFAULT_PERF_SCREENSHARE_WIDTH
}

#[inline]
const fn default_screenshare_height() -> u32 {
    DEFAULT_PERF_SCREENSHARE_HEIGHT
}

#[inline]
const fn default_screenshare_fps() -> u32 {
    DEFAULT_PERF_SCREENSHARE_FPS
}

/// Typed control command parsed from one newline-delimited JSON line in `RATRIX_PERF_CONTROL_FILE`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum PerfControlCommand {
    /// Triggers the normal Matrix password login flow (same path as submitting the login form).
    Login {
        homeserver_url: String,
        username: String,
        password: String,
    },
    /// Selects the target Matrix room immediately if synced, or once it appears in sync state.
    SelectRoom { room_id: String },
    /// Selects the room (if needed) and joins the encrypted MatrixRTC voice call.
    JoinCall { room_id: String },
    /// Disconnects from the active call.
    LeaveCall,
    /// Starts screenshare; when `synthetic` is `true`, uses the animated synthetic producer
    /// without opening any OS portal picker.
    StartScreenshare {
        #[serde(default = "default_screenshare_width")]
        width: u32,
        #[serde(default = "default_screenshare_height")]
        height: u32,
        #[serde(default = "default_screenshare_fps")]
        fps: u32,
        #[serde(default)]
        synthetic: bool,
    },
    /// Stops active local screenshare.
    StopScreenshare,
    /// Subscribes to / opens the first available remote screenshare video stream in the active call.
    WatchRemoteStream,
    /// Stops watching the active remote screenshare stream (exercising decoder/texture teardown).
    StopWatchingRemoteStream,
    /// Triggers the exact same close-to-tray path as `DesktopEvent::HideWindow`.
    HideToTray,
    /// Triggers the exact same tray restore path as `DesktopEvent::ShowWindow`.
    ShowFromTray,
    /// Triggers graceful shutdown (`DesktopEvent::QuitRequested`).
    Quit,
}

impl fmt::Debug for PerfControlCommand {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Login {
                homeserver_url,
                username,
                password: _,
            } => f
                .debug_struct("Login")
                .field("homeserver_url", homeserver_url)
                .field("username", username)
                .field("password", &"[REDACTED]")
                .finish(),
            Self::SelectRoom { room_id } => f
                .debug_struct("SelectRoom")
                .field("room_id", room_id)
                .finish(),
            Self::JoinCall { room_id } => f
                .debug_struct("JoinCall")
                .field("room_id", room_id)
                .finish(),
            Self::LeaveCall => f.write_str("LeaveCall"),
            Self::StartScreenshare {
                width,
                height,
                fps,
                synthetic,
            } => f
                .debug_struct("StartScreenshare")
                .field("width", width)
                .field("height", height)
                .field("fps", fps)
                .field("synthetic", synthetic)
                .finish(),
            Self::StopScreenshare => f.write_str("StopScreenshare"),
            Self::WatchRemoteStream => f.write_str("WatchRemoteStream"),
            Self::StopWatchingRemoteStream => f.write_str("StopWatchingRemoteStream"),
            Self::HideToTray => f.write_str("HideToTray"),
            Self::ShowFromTray => f.write_str("ShowFromTray"),
            Self::Quit => f.write_str("Quit"),
        }
    }
}

/// Parses a single trimmed JSONL line into a [`PerfControlCommand`].
pub fn parse_perf_control_line(line: &str) -> Result<PerfControlCommand, serde_json::Error> {
    serde_json::from_str::<PerfControlCommand>(line.trim())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserializes_all_perf_control_commands_and_redacts_password_in_debug() {
        let login = parse_perf_control_line(
            r#"{"cmd":"login","homeserver_url":"http://127.0.0.1:8008","username":"alice","password":"super-secret-password"}"#,
        )
        .expect("login");
        assert_eq!(
            login,
            PerfControlCommand::Login {
                homeserver_url: "http://127.0.0.1:8008".to_owned(),
                username: "alice".to_owned(),
                password: "super-secret-password".to_owned(),
            }
        );
        let debug_str = format!("{login:?}");
        assert!(
            !debug_str.contains("super-secret-password"),
            "Debug formatting must redact login password"
        );
        assert!(debug_str.contains("[REDACTED]"));

        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"select_room","room_id":"!room:localhost"}"#)
                .expect("select_room"),
            PerfControlCommand::SelectRoom {
                room_id: "!room:localhost".to_owned(),
            }
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"join_call","room_id":"!room:localhost"}"#)
                .expect("join_call"),
            PerfControlCommand::JoinCall {
                room_id: "!room:localhost".to_owned(),
            }
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"leave_call"}"#).expect("leave_call"),
            PerfControlCommand::LeaveCall
        );
        assert_eq!(
            parse_perf_control_line(
                r#"{"cmd":"start_screenshare","width":1920,"height":1080,"fps":60,"synthetic":true}"#,
            )
            .expect("start_screenshare explicit"),
            PerfControlCommand::StartScreenshare {
                width: 1920,
                height: 1080,
                fps: 60,
                synthetic: true,
            }
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"start_screenshare"}"#)
                .expect("start_screenshare defaults"),
            PerfControlCommand::StartScreenshare {
                width: 1920,
                height: 1080,
                fps: 60,
                synthetic: false,
            }
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"stop_screenshare"}"#).expect("stop_screenshare"),
            PerfControlCommand::StopScreenshare
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"watch_remote_stream"}"#)
                .expect("watch_remote_stream"),
            PerfControlCommand::WatchRemoteStream
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"stop_watching_remote_stream"}"#)
                .expect("stop_watching_remote_stream"),
            PerfControlCommand::StopWatchingRemoteStream
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"hide_to_tray"}"#).expect("hide_to_tray"),
            PerfControlCommand::HideToTray
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"show_from_tray"}"#).expect("show_from_tray"),
            PerfControlCommand::ShowFromTray
        );
        assert_eq!(
            parse_perf_control_line(r#"{"cmd":"quit"}"#).expect("quit"),
            PerfControlCommand::Quit
        );
    }

    #[test]
    fn malformed_or_unknown_lines_return_err_without_panicking() {
        for bad in [
            "",
            "not json",
            "{}",
            r#"{"cmd":"unknown_action"}"#,
            r#"{"cmd":"login","homeserver_url":"http://127.0.0.1:8008"}"#,
            r#"{"cmd":"select_room"}"#,
            r#"{"cmd":"join_call","room_id":123}"#,
            r#"{"cmd":"start_screenshare","width":"1080p"}"#,
        ] {
            assert!(
                parse_perf_control_line(bad).is_err(),
                "expected parse failure for: {bad}"
            );
        }
    }
}
