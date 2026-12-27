//! Opt-in performance state telemetry types for `scripts/perf_baseline.py`.
//!
//! `PerfStateSnapshot` mirrors the minimal phase-relevant fields from `AppState`, `UiRtcState`,
//! and `ForegroundCoordinator`. `PerfStateEmitter` owns an optional host-provided sink callback
//! (`PerfStateSinkFn`) plus the last emitted snapshot, comparing all fields except `ts_ms` so
//! unchanged updates (telemetry ticks, pointer moves) perform zero I/O.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use ratrix_core::{AuthState, SyncLifecycle};
use serde::{Deserialize, Serialize};

use crate::rtc_bridge::{UiCallConnectionState, UiCallTelemetry, UiResolutionPreset, UiRtcState};

/// Schema version emitted in every JSONL telemetry line.
pub const PERF_STATE_SCHEMA_V: u32 = 1;

/// Host-supplied sink invoked only when `RATRIX_PERF_STATE_FILE` is configured and state changes.
pub type PerfStateSinkFn = Arc<dyn Fn(&PerfStateSnapshot) + Send + Sync + 'static>;

/// Compact, phase-relevant snapshot serialized as one JSONL line for `perf_baseline.py`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerfStateSnapshot {
    pub schema_v: u32,
    pub ts_ms: u64,
    pub pid: u32,
    pub auth: Cow<'static, str>,
    pub sync: Cow<'static, str>,
    pub call: Cow<'static, str>,
    pub active_room_encrypted: bool,
    pub local_share_active: bool,
    pub local_share_res: Option<String>,
    pub local_share_fps: Option<u32>,
    pub remote_video_published_count: usize,
    pub remote_video_subscribed_count: usize,
    pub remote_video_attached_count: usize,
    pub remote_audio_published_count: usize,
    pub remote_audio_subscribed_count: usize,
    pub fullscreen: bool,
    pub popout_active: bool,
    #[serde(default)]
    pub in_tray: bool,
    pub shutting_down: bool,
}

impl PerfStateSnapshot {
    /// Returns `true` when every phase-relevant field matches `other` (ignoring `ts_ms`).
    pub fn same_state(&self, other: &Self) -> bool {
        self.schema_v == other.schema_v
            && self.pid == other.pid
            && self.auth == other.auth
            && self.sync == other.sync
            && self.call == other.call
            && self.active_room_encrypted == other.active_room_encrypted
            && self.local_share_active == other.local_share_active
            && self.local_share_res == other.local_share_res
            && self.local_share_fps == other.local_share_fps
            && self.remote_video_published_count == other.remote_video_published_count
            && self.remote_video_subscribed_count == other.remote_video_subscribed_count
            && self.remote_video_attached_count == other.remote_video_attached_count
            && self.remote_audio_published_count == other.remote_audio_published_count
            && self.remote_audio_subscribed_count == other.remote_audio_subscribed_count
            && self.fullscreen == other.fullscreen
            && self.popout_active == other.popout_active
            && self.in_tray == other.in_tray
            && self.shutting_down == other.shutting_down
    }

    /// Serializes this snapshot as a single JSON object line ending with `\n`.
    pub fn to_jsonl_line(&self) -> String {
        let mut out = String::with_capacity(304);
        out.push_str("{\"schema_v\":");
        let _ = write!(out, "{}", self.schema_v);
        out.push_str(",\"ts_ms\":");
        let _ = write!(out, "{}", self.ts_ms);
        out.push_str(",\"pid\":");
        let _ = write!(out, "{}", self.pid);
        out.push_str(",\"auth\":");
        push_json_str(&mut out, &self.auth);
        out.push_str(",\"sync\":");
        push_json_str(&mut out, &self.sync);
        out.push_str(",\"call\":");
        push_json_str(&mut out, &self.call);
        out.push_str(",\"active_room_encrypted\":");
        out.push_str(if self.active_room_encrypted {
            "true"
        } else {
            "false"
        });
        out.push_str(",\"local_share_active\":");
        out.push_str(if self.local_share_active {
            "true"
        } else {
            "false"
        });
        out.push_str(",\"local_share_res\":");
        match self.local_share_res.as_deref() {
            Some(res) => push_json_str(&mut out, res),
            None => out.push_str("null"),
        }
        out.push_str(",\"local_share_fps\":");
        match self.local_share_fps {
            Some(fps) => {
                let _ = write!(out, "{fps}");
            }
            None => out.push_str("null"),
        }
        out.push_str(",\"remote_video_published_count\":");
        let _ = write!(out, "{}", self.remote_video_published_count);
        out.push_str(",\"remote_video_subscribed_count\":");
        let _ = write!(out, "{}", self.remote_video_subscribed_count);
        out.push_str(",\"remote_video_attached_count\":");
        let _ = write!(out, "{}", self.remote_video_attached_count);
        out.push_str(",\"remote_audio_published_count\":");
        let _ = write!(out, "{}", self.remote_audio_published_count);
        out.push_str(",\"remote_audio_subscribed_count\":");
        let _ = write!(out, "{}", self.remote_audio_subscribed_count);
        out.push_str(",\"fullscreen\":");
        out.push_str(if self.fullscreen { "true" } else { "false" });
        out.push_str(",\"popout_active\":");
        out.push_str(if self.popout_active { "true" } else { "false" });
        out.push_str(",\"in_tray\":");
        out.push_str(if self.in_tray { "true" } else { "false" });
        out.push_str(",\"shutting_down\":");
        out.push_str(if self.shutting_down { "true" } else { "false" });
        out.push_str("}\n");
        out
    }
}

/// Formats the active local screenshare resolution for `PerfStateSnapshot.local_share_res`.
///
/// Prefers the live `OutboundRtp` encoded resolution reported in `active_resolution` so any
/// downscaling (for example `1280x720` when `1080p` was requested) is faithfully surfaced
/// instead of masked by the configured preset. Falls back to `preset` before the first 1 Hz
/// telemetry tick arrives.
pub fn format_active_share_resolution(
    active_resolution: Option<(u32, u32)>,
    preset: UiResolutionPreset,
) -> String {
    if let Some((w, h)) = active_resolution {
        if w > 0 && h > 0 {
            return match (w, h) {
                (1280, 720) => "720p".to_owned(),
                (1920, 1080) => "1080p".to_owned(),
                (2560, 1440) => "1440p".to_owned(),
                (3840, 2160) => "2160p".to_owned(),
                _ => format!("{w}x{h}"),
            };
        }
    }
    match preset {
        UiResolutionPreset::P720 => "720p",
        UiResolutionPreset::P1080 => "1080p",
        UiResolutionPreset::P1440 => "1440p",
        UiResolutionPreset::Native => "native",
    }
    .to_owned()
}

/// Builds a snapshot from current coordinator state using current epoch milliseconds.
#[allow(clippy::too_many_arguments)]
pub fn build_perf_state_snapshot(
    auth: &AuthState,
    sync: SyncLifecycle,
    active_room_encrypted: bool,
    rtc: &UiRtcState,
    active_telemetry: Option<&UiCallTelemetry>,
    remote_video_attached_count: usize,
    fullscreen: bool,
    popout_active: bool,
    in_tray: bool,
    shutting_down: bool,
) -> PerfStateSnapshot {
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0);
    let live_resolution = active_telemetry
        .and_then(|t| t.resolution)
        .or(rtc.telemetry.resolution);
    let (local_share_active, local_share_res, local_share_fps) =
        if let Some(plan) = rtc.active_screenshare.as_ref() {
            let res = format_active_share_resolution(live_resolution, plan.config.resolution);
            (true, Some(res), Some(plan.config.fps.as_u32()))
        } else {
            (false, None, None)
        };
    let mut remote_video_published_count = 0usize;
    let mut remote_video_subscribed_count = 0usize;
    let mut remote_audio_published_count = 0usize;
    let mut remote_audio_subscribed_count = 0usize;
    for p in rtc.participants.values() {
        if p.has_screenshare_video {
            remote_video_published_count += 1;
            if p.screenshare_video_subscribed {
                remote_video_subscribed_count += 1;
            }
        }
        if p.has_screenshare_audio {
            remote_audio_published_count += 1;
            if p.screenshare_audio_subscribed {
                remote_audio_subscribed_count += 1;
            }
        }
    }
    PerfStateSnapshot {
        schema_v: PERF_STATE_SCHEMA_V,
        ts_ms,
        pid: std::process::id(),
        auth: Cow::Borrowed(auth_tag(auth)),
        sync: Cow::Borrowed(sync_tag(sync)),
        call: Cow::Borrowed(call_tag(&rtc.connection)),
        active_room_encrypted,
        local_share_active,
        local_share_res,
        local_share_fps,
        remote_video_published_count,
        remote_video_subscribed_count,
        remote_video_attached_count,
        remote_audio_published_count,
        remote_audio_subscribed_count,
        fullscreen,
        popout_active,
        in_tray,
        shutting_down,
    }
}

/// Deduplicating emitter that stays inert (`None`) when telemetry is disabled.
#[derive(Default)]
pub struct PerfStateEmitter {
    sink: Option<PerfStateSinkFn>,
    last: Option<PerfStateSnapshot>,
}

impl PerfStateEmitter {
    pub fn new(sink: Option<PerfStateSinkFn>) -> Self {
        Self { sink, last: None }
    }

    #[inline]
    pub fn is_enabled(&self) -> bool {
        self.sink.is_some()
    }

    /// Calls `build` and invokes the sink only when enabled and state changed (ignoring `ts_ms`).
    pub fn maybe_emit(&mut self, build: impl FnOnce() -> PerfStateSnapshot) -> bool {
        let Some(sink) = self.sink.as_ref() else {
            return false;
        };
        let next = build();
        if self
            .last
            .as_ref()
            .is_some_and(|prev| prev.same_state(&next))
        {
            return false;
        }
        sink(&next);
        self.last = Some(next);
        true
    }
}

fn auth_tag(auth: &AuthState) -> &'static str {
    match auth {
        AuthState::LoggedOut => "logged_out",
        AuthState::Discovering { .. } => "discovering",
        AuthState::AwaitingOAuthBrowser { .. } => "oauth",
        AuthState::Authenticating { .. } => "authenticating",
        AuthState::LoggedIn(_) => "logged_in",
        AuthState::Failed { .. } => "failed",
    }
}

fn sync_tag(sync: SyncLifecycle) -> &'static str {
    match sync {
        SyncLifecycle::Offline => "offline",
        SyncLifecycle::Connecting => "connecting",
        SyncLifecycle::Syncing => "syncing",
        SyncLifecycle::Reconnecting => "reconnecting",
    }
}

fn call_tag(conn: &UiCallConnectionState) -> &'static str {
    match conn {
        UiCallConnectionState::Idle => "idle",
        UiCallConnectionState::DiscoveringFocus => "discovering_focus",
        UiCallConnectionState::Joining => "joining",
        UiCallConnectionState::Connected => "connected",
        UiCallConnectionState::Reconnecting => "reconnecting",
        UiCallConnectionState::Failed(_) => "failed",
    }
}

fn push_json_str(out: &mut String, value: &str) {
    out.push('"');
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn sample_snapshot(ts_ms: u64) -> PerfStateSnapshot {
        PerfStateSnapshot {
            schema_v: PERF_STATE_SCHEMA_V,
            ts_ms,
            pid: 4242,
            auth: Cow::Borrowed("logged_out"),
            sync: Cow::Borrowed("offline"),
            call: Cow::Borrowed("idle"),
            active_room_encrypted: false,
            local_share_active: false,
            local_share_res: None,
            local_share_fps: None,
            remote_video_published_count: 0,
            remote_video_subscribed_count: 0,
            remote_video_attached_count: 0,
            remote_audio_published_count: 0,
            remote_audio_subscribed_count: 0,
            fullscreen: false,
            popout_active: false,
            in_tray: false,
            shutting_down: false,
        }
    }

    #[test]
    fn jsonl_serialization_includes_all_fields_nulls_and_escapes_strings() {
        let s_null = sample_snapshot(1234);
        let line_null = s_null.to_jsonl_line();
        assert!(line_null.ends_with('\n'));
        assert_eq!(
            line_null.trim_end(),
            "{\"schema_v\":1,\"ts_ms\":1234,\"pid\":4242,\"auth\":\"logged_out\",\"sync\":\"offline\",\"call\":\"idle\",\"active_room_encrypted\":false,\"local_share_active\":false,\"local_share_res\":null,\"local_share_fps\":null,\"remote_video_published_count\":0,\"remote_video_subscribed_count\":0,\"remote_video_attached_count\":0,\"remote_audio_published_count\":0,\"remote_audio_subscribed_count\":0,\"fullscreen\":false,\"popout_active\":false,\"in_tray\":false,\"shutting_down\":false}"
        );

        let mut s_escaped = sample_snapshot(5678);
        s_escaped.local_share_active = true;
        s_escaped.local_share_res = Some("1080p\"\\\n\t\u{01}".to_owned());
        s_escaped.local_share_fps = Some(60);
        s_escaped.fullscreen = true;
        s_escaped.popout_active = true;
        s_escaped.in_tray = true;
        s_escaped.shutting_down = true;
        let line_escaped = s_escaped.to_jsonl_line();
        assert!(line_escaped.contains("\"local_share_res\":\"1080p\\\"\\\\\\n\\t\\u0001\""));
        assert!(line_escaped.contains("\"local_share_fps\":60"));
        assert!(line_escaped.contains("\"fullscreen\":true"));
        assert!(line_escaped.contains("\"popout_active\":true"));
        assert!(line_escaped.contains("\"in_tray\":true"));
        assert!(line_escaped.contains("\"shutting_down\":true"));
    }

    #[test]
    fn in_tray_serde_default_and_round_trip() {
        // Legacy JSONL payload omitting `in_tray` must deserialize with `in_tray == false`.
        let legacy_json = "{\"schema_v\":1,\"ts_ms\":1234,\"pid\":4242,\"auth\":\"logged_in\",\"sync\":\"syncing\",\"call\":\"idle\",\"active_room_encrypted\":true,\"local_share_active\":false,\"local_share_res\":null,\"local_share_fps\":null,\"remote_video_published_count\":0,\"remote_video_subscribed_count\":0,\"remote_video_attached_count\":0,\"remote_audio_published_count\":0,\"remote_audio_subscribed_count\":0,\"fullscreen\":false,\"popout_active\":false,\"shutting_down\":false}";
        let parsed_legacy: PerfStateSnapshot =
            serde_json::from_str(legacy_json).expect("legacy JSON without in_tray must parse");
        assert!(!parsed_legacy.in_tray);
        assert_eq!(parsed_legacy.auth, "logged_in");

        // Round-trip via both `to_jsonl_line()` and `serde_json::to_string()` preserves `in_tray`.
        let mut tray_snap = sample_snapshot(9001);
        tray_snap.auth = Cow::Borrowed("logged_in");
        tray_snap.sync = Cow::Borrowed("syncing");
        tray_snap.in_tray = true;

        let jsonl = tray_snap.to_jsonl_line();
        let from_jsonl: PerfStateSnapshot =
            serde_json::from_str(jsonl.trim_end()).expect("jsonl line must parse via serde_json");
        assert_eq!(from_jsonl, tray_snap);
        assert!(from_jsonl.in_tray);

        let via_serde = serde_json::to_string(&tray_snap).expect("serialize snapshot");
        let round_tripped: PerfStateSnapshot =
            serde_json::from_str(&via_serde).expect("deserialize snapshot");
        assert_eq!(round_tripped, tray_snap);
        assert!(round_tripped.in_tray);
    }

    #[test]
    fn emitter_deduplicates_ignoring_ts_ms_and_skips_when_disabled() {
        let mut disabled = PerfStateEmitter::new(None);
        let mut built = false;
        assert!(!disabled.maybe_emit(|| {
            built = true;
            sample_snapshot(1)
        }));
        assert!(!built, "disabled emitter must not construct snapshots");

        let recorded: Arc<Mutex<Vec<PerfStateSnapshot>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&recorded);
        let mut emitter = PerfStateEmitter::new(Some(Arc::new(move |snap| {
            rec_clone.lock().unwrap().push(snap.clone());
        })));

        assert!(emitter.maybe_emit(|| sample_snapshot(100)));
        assert!(!emitter.maybe_emit(|| sample_snapshot(200)));

        let mut changed = sample_snapshot(300);
        changed.fullscreen = true;
        assert!(emitter.maybe_emit(|| changed));

        let mut tray_hidden = sample_snapshot(350);
        tray_hidden.fullscreen = true;
        tray_hidden.in_tray = true;
        assert!(emitter.maybe_emit(|| tray_hidden));

        let mut changed2 = sample_snapshot(400);
        changed2.fullscreen = true;
        changed2.in_tray = false;
        changed2.remote_video_attached_count = 1;
        changed2.remote_audio_published_count = 1;
        changed2.remote_audio_subscribed_count = 1;
        assert!(emitter.maybe_emit(|| changed2));

        let seen = recorded.lock().unwrap();
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[0].ts_ms, 100);
        assert!(seen[1].fullscreen);
        assert!(seen[2].in_tray);
        assert!(!seen[3].in_tray);
        assert_eq!(seen[3].remote_video_attached_count, 1);
        assert_eq!(seen[3].remote_audio_subscribed_count, 1);
    }

    #[test]
    fn build_perf_state_snapshot_reports_live_encoded_resolution_when_available() {
        use crate::rtc_bridge::{
            UiEncoderBackend, UiFrameRatePreset, UiResolvedScreensharePlan, UiScreenshareConfig,
        };

        let rtc = UiRtcState {
            connection: UiCallConnectionState::Connected,
            active_screenshare: Some(UiResolvedScreensharePlan {
                config: UiScreenshareConfig {
                    resolution: UiResolutionPreset::P1080,
                    fps: UiFrameRatePreset::Fps60,
                    preserve_resolution: true,
                    ..Default::default()
                },
                selected_encoder_backend: UiEncoderBackend::Software,
                selected_encoder_name: "Software".to_owned(),
                fallback_reason: None,
            }),
            ..Default::default()
        };

        // Before the first telemetry tick, falls back to the configured preset.
        let initial = build_perf_state_snapshot(
            &AuthState::LoggedOut,
            SyncLifecycle::Offline,
            true,
            &rtc,
            None,
            0,
            false,
            false,
            false,
            false,
        );
        assert_eq!(initial.local_share_res.as_deref(), Some("1080p"));
        assert_eq!(initial.local_share_fps, Some(60));

        // When OutboundRtp telemetry reports 1280x720, local_share_res must NOT mask it as 1080p.
        let downscaled_telemetry = UiCallTelemetry {
            resolution: Some((1280, 720)),
            fps: 60.0,
            ..Default::default()
        };
        let downscaled = build_perf_state_snapshot(
            &AuthState::LoggedOut,
            SyncLifecycle::Offline,
            true,
            &rtc,
            Some(&downscaled_telemetry),
            0,
            false,
            false,
            false,
            false,
        );
        assert_eq!(downscaled.local_share_res.as_deref(), Some("720p"));

        // When OutboundRtp telemetry reports true 1920x1080, local_share_res reports 1080p.
        let full_telemetry = UiCallTelemetry {
            resolution: Some((1920, 1080)),
            fps: 60.0,
            ..Default::default()
        };
        let full = build_perf_state_snapshot(
            &AuthState::LoggedOut,
            SyncLifecycle::Offline,
            true,
            &rtc,
            Some(&full_telemetry),
            0,
            false,
            false,
            false,
            false,
        );
        assert_eq!(full.local_share_res.as_deref(), Some("1080p"));
        assert_eq!(
            format_active_share_resolution(Some((1600, 900)), UiResolutionPreset::P1080),
            "1600x900"
        );
    }
}
