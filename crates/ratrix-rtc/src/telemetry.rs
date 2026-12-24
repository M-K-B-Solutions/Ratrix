//! Live 1 Hz call telemetry snapshots, delta bitrate/loss calculation, and monospace HUD formatting.

use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use ratrix_media::{EncoderBackend, VideoCodec};
use serde::{Deserialize, Serialize};

/// Honest end-to-end encryption lock state for the active RTC call.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallE2eeStatus {
    #[default]
    Unencrypted,
    NegotiatingKeys {
        keys_installed: usize,
        expected_peers: usize,
    },
    Locked {
        cipher: String,
        peers_verified: usize,
    },
    Error {
        reason: String,
    },
}

impl CallE2eeStatus {
    /// Strict monochrome status tag for the HUD (`SPEC.md` §5.3).
    #[inline]
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Unencrypted => "[E2EE: OFF]",
            Self::NegotiatingKeys { .. } => "[E2EE: SYNCING]",
            Self::Locked { .. } => "[E2EE: LOCKED]",
            Self::Error { .. } => "[E2EE: ERROR]",
        }
    }

    #[inline]
    pub const fn is_locked(&self) -> bool {
        matches!(self, Self::Locked { .. })
    }
}

/// Live 1 Hz telemetry snapshot rendered in the monochrome call telemetry HUD (`SPEC.md` §4.4).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallTelemetry {
    pub video_codec: Option<VideoCodec>,
    pub audio_codec: String,
    pub resolution: Option<(u32, u32)>,
    pub fps: f32,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub rtt_ms: Option<u32>,
    pub packet_loss_pct: f32,
    pub encoder_backend: Option<EncoderBackend>,
    pub encoder_implementation: Option<String>,
    pub e2ee_status: CallE2eeStatus,
    pub sample_timestamp_ms: u64,
    /// Video freeze count observed during the latest 1 Hz telemetry window.
    #[serde(default)]
    pub freeze_count_delta: u32,
    /// Cumulative video freeze duration (ms) observed during the latest 1 Hz telemetry window.
    #[serde(default)]
    pub total_freeze_duration_ms_delta: u32,
    /// True when the active outbound video sender reports `quality_limitation_reason == Bandwidth`.
    #[serde(default)]
    pub bandwidth_limited: bool,
}

impl Default for CallTelemetry {
    fn default() -> Self {
        Self {
            video_codec: None,
            audio_codec: "opus".to_owned(),
            resolution: None,
            fps: 0.0,
            video_bitrate_kbps: 0,
            audio_bitrate_kbps: 0,
            rtt_ms: None,
            packet_loss_pct: 0.0,
            encoder_backend: None,
            encoder_implementation: None,
            e2ee_status: CallE2eeStatus::Unencrypted,
            sample_timestamp_ms: 0,
            freeze_count_delta: 0,
            total_freeze_duration_ms_delta: 0,
            bandwidth_limited: false,
        }
    }
}

impl CallTelemetry {
    /// Formats a deterministic, tabular monospace summary line for the call stage HUD.
    pub fn format_hud_line(&self) -> String {
        let video_part = match (self.video_codec, self.resolution) {
            (Some(codec), Some((w, h))) => {
                format!("{} {}x{}@{:.0}", codec.label(), w, h, self.fps.round())
            }
            (Some(codec), None) => format!("{} @{:.0}fps", codec.label(), self.fps.round()),
            (None, _) => format!("AUDIO:{}", self.audio_codec.to_uppercase()),
        };

        let total_kbps = self
            .video_bitrate_kbps
            .saturating_add(self.audio_bitrate_kbps);
        let rtt_part = match self.rtt_ms {
            Some(ms) => format!("RTT {ms}ms"),
            None => "RTT --".to_owned(),
        };
        let backend_part = if self.video_codec.is_some()
            && (is_software_encoder_implementation(self.encoder_implementation.as_deref())
                || matches!(self.encoder_backend, Some(EncoderBackend::Software)))
        {
            "CPU (SW)"
        } else {
            self.encoder_backend
                .map(short_backend_tag)
                .unwrap_or("OPUS")
        };

        format!(
            "{video_part} | {total_kbps} kbps | {rtt_part} | LOSS {:.1}% | {backend_part} | {}",
            self.packet_loss_pct.clamp(0.0, 100.0),
            self.e2ee_status.tag(),
        )
    }
}

/// Returns `true` when `libwebrtc`'s reported `encoder_implementation` string identifies a CPU
/// software encoder (even if hardware acceleration was preferred).
pub fn is_software_encoder_implementation(impl_name: Option<&str>) -> bool {
    let Some(name) = impl_name else {
        return false;
    };
    let lower = name.to_ascii_lowercase();
    lower.contains("openh264")
        || lower.contains("libvpx")
        || lower.contains("libaom")
        || lower.contains("svt")
        || lower.contains("software")
        || lower.contains("x264")
}

#[inline]
const fn short_backend_tag(backend: EncoderBackend) -> &'static str {
    match backend {
        EncoderBackend::Nvenc => "NVENC",
        EncoderBackend::Vaapi => "VA-API",
        EncoderBackend::MediaFoundation => "MF-HW",
        EncoderBackend::Software => "CPU (SW)",
    }
}

/// Cumulative transport counters polled once per second from the active WebRTC session.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RawTransportStats {
    pub timestamp_ms: u64,
    pub video_bytes_total: u64,
    pub audio_bytes_total: u64,
    pub video_frames_total: u64,
    pub packets_received_or_sent_total: u64,
    pub packets_lost_total: u64,
    pub active_video_codec: Option<VideoCodec>,
    pub active_resolution: Option<(u32, u32)>,
    pub reported_fps: Option<f32>,
    pub rtt_ms: Option<u32>,
    pub encoder_implementation: Option<String>,
    /// Decoder implementation reported by remote video `inbound-rtp` stats (e.g. `NVDEC` or
    /// `libvpx`), when non-empty.
    pub decoder_implementation: Option<String>,
    /// Resolution of the first active remote video `inbound-rtp` stream, when reported.
    pub inbound_video_resolution: Option<(u32, u32)>,
    /// Codec of the first active remote video `inbound-rtp` stream, when reported.
    pub inbound_video_codec: Option<VideoCodec>,
    /// Cumulative remote video freeze count from `inbound-rtp` stats.
    pub freeze_count_total: u32,
    /// Cumulative remote video freeze duration (ms) from `inbound-rtp` stats.
    pub total_freeze_duration_ms_total: u64,
    /// True when any active outbound video sender reports `QualityLimitationReason::Bandwidth`.
    pub bandwidth_limited: bool,
}

/// Computes delta rates (`kbps`, `fps`, `packet_loss_pct`) between consecutive 1 Hz stats polls.
#[derive(Debug, Default, Clone)]
pub struct TelemetryAggregator {
    prev: Option<RawTransportStats>,
}

impl TelemetryAggregator {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.prev = None;
    }

    /// Zeros cached video counters cleanly when a local or remote screenshare stops while voice
    /// telemetry continues at 1 Hz.
    pub fn clear_video(&mut self) {
        if let Some(prev) = &mut self.prev {
            prev.video_bytes_total = 0;
            prev.video_frames_total = 0;
            prev.active_video_codec = None;
            prev.active_resolution = None;
            prev.reported_fps = None;
            prev.encoder_implementation = None;
            prev.decoder_implementation = None;
            prev.inbound_video_resolution = None;
            prev.inbound_video_codec = None;
            prev.freeze_count_total = 0;
            prev.total_freeze_duration_ms_total = 0;
            prev.bandwidth_limited = false;
        }
    }

    pub fn update(
        &mut self,
        sample: RawTransportStats,
        active_backend: Option<EncoderBackend>,
        e2ee_status: CallE2eeStatus,
    ) -> CallTelemetry {
        let (
            video_bitrate_kbps,
            audio_bitrate_kbps,
            fps,
            packet_loss_pct,
            freeze_count_delta,
            total_freeze_duration_ms_delta,
        ) = if let Some(prev) = &self.prev {
            let dt_ms = sample.timestamp_ms.saturating_sub(prev.timestamp_ms);
            let freezes = sample
                .freeze_count_total
                .saturating_sub(prev.freeze_count_total);
            let freeze_ms = u32::try_from(
                sample
                    .total_freeze_duration_ms_total
                    .saturating_sub(prev.total_freeze_duration_ms_total),
            )
            .unwrap_or(u32::MAX);
            if dt_ms > 0 {
                let v_bytes = sample
                    .video_bytes_total
                    .saturating_sub(prev.video_bytes_total);
                let a_bytes = sample
                    .audio_bytes_total
                    .saturating_sub(prev.audio_bytes_total);
                let v_kbps = ((v_bytes as f64 * 8.0) / dt_ms as f64).round() as u32;
                let a_kbps = ((a_bytes as f64 * 8.0) / dt_ms as f64).round() as u32;

                let delta_frames = sample
                    .video_frames_total
                    .saturating_sub(prev.video_frames_total);
                let measured_fps = sample
                    .reported_fps
                    .unwrap_or((delta_frames as f64 * 1000.0 / dt_ms as f64) as f32);

                let delta_pkts = sample
                    .packets_received_or_sent_total
                    .saturating_sub(prev.packets_received_or_sent_total);
                let delta_lost = sample
                    .packets_lost_total
                    .saturating_sub(prev.packets_lost_total);
                let total_window = delta_pkts.saturating_add(delta_lost);
                let loss_pct = if total_window > 0 {
                    (delta_lost as f64 * 100.0 / total_window as f64) as f32
                } else {
                    0.0
                };

                (
                    v_kbps,
                    a_kbps,
                    measured_fps.max(0.0),
                    loss_pct,
                    freezes,
                    freeze_ms,
                )
            } else {
                (
                    0,
                    0,
                    sample.reported_fps.unwrap_or(0.0),
                    0.0,
                    freezes,
                    freeze_ms,
                )
            }
        } else {
            (0, 0, sample.reported_fps.unwrap_or(0.0), 0.0, 0, 0)
        };

        let out = CallTelemetry {
            video_codec: sample.active_video_codec,
            audio_codec: "opus".to_owned(),
            resolution: sample.active_resolution,
            fps,
            video_bitrate_kbps,
            audio_bitrate_kbps,
            rtt_ms: sample.rtt_ms,
            packet_loss_pct,
            encoder_backend: active_backend,
            encoder_implementation: sample.encoder_implementation.clone(),
            e2ee_status,
            sample_timestamp_ms: sample.timestamp_ms,
            freeze_count_delta,
            total_freeze_duration_ms_delta,
            bandwidth_limited: sample.bandwidth_limited,
        };

        self.prev = Some(sample);
        out
    }
}

// ---------------------------------------------------------------------------------------------
// Structured ~5 s screenshare frame-drop telemetry.
//
// The pure types below are filled from `libwebrtc` `RtcStats` by `livekit_transport` and logged
// as one compact `tracing::info!` line, so a single log grep answers "where did frames go?":
// capture -> I420 convert -> `capture_frame` -> encoder -> pacer/BWE -> SFU -> viewer decode.
// ---------------------------------------------------------------------------------------------

/// Cadence of the structured screenshare frame-drop summary.
pub const SCREENSHARE_STATS_LOG_INTERVAL: Duration = Duration::from_secs(5);

/// Upper bound on per-window I420 conversion samples (≈ 8 s at 120 fps); oldest are discarded.
const CONVERT_SAMPLE_WINDOW_CAP: usize = 1024;

/// Rate gate for periodic summaries: the first call arms the window, then one emit per interval.
#[derive(Debug, Clone)]
pub struct StatsLogGate {
    interval: Duration,
    window_started: Option<Instant>,
}

impl StatsLogGate {
    pub const fn new(interval: Duration) -> Self {
        Self {
            interval,
            window_started: None,
        }
    }

    pub fn should_emit(&mut self, now: Instant) -> bool {
        match self.window_started {
            None => {
                self.window_started = Some(now);
                false
            }
            Some(started) if now.saturating_duration_since(started) >= self.interval => {
                self.window_started = Some(now);
                true
            }
            Some(_) => false,
        }
    }
}

#[derive(Debug, Default)]
struct CaptureWindowAccum {
    live_frames: u64,
    keepalive_frames: u64,
    capture_rejected: u64,
    convert_failed: u64,
    convert_us: Vec<u32>,
}

/// Capture-side counters written by the local screenshare video pump (one short lock per frame)
/// and drained by the periodic summary.
#[derive(Debug, Default)]
pub struct ScreenshareCaptureStats {
    inner: Mutex<CaptureWindowAccum>,
}

impl ScreenshareCaptureStats {
    fn lock(&self) -> std::sync::MutexGuard<'_, CaptureWindowAccum> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Clears all counters (new screenshare publish).
    pub fn reset(&self) {
        *self.lock() = CaptureWindowAccum::default();
    }

    /// Records one `convert_raw_frame_to_i420` call.
    pub fn record_convert(&self, elapsed: Duration, ok: bool) {
        let mut g = self.lock();
        if !ok {
            g.convert_failed = g.convert_failed.saturating_add(1);
        }
        if g.convert_us.len() >= CONVERT_SAMPLE_WINDOW_CAP {
            g.convert_us.remove(0);
        }
        g.convert_us
            .push(u32::try_from(elapsed.as_micros()).unwrap_or(u32::MAX));
    }

    /// Records one `NativeVideoSource::capture_frame` call (`accepted == false` is a drop).
    pub fn record_capture(&self, keepalive: bool, accepted: bool) {
        let mut g = self.lock();
        if keepalive {
            g.keepalive_frames = g.keepalive_frames.saturating_add(1);
        } else {
            g.live_frames = g.live_frames.saturating_add(1);
        }
        if !accepted {
            g.capture_rejected = g.capture_rejected.saturating_add(1);
        }
    }

    /// Drains the current window into a summary and starts a fresh one.
    pub fn take_window(&self) -> CaptureWindowSummary {
        let mut acc = std::mem::take(&mut *self.lock());
        CaptureWindowSummary {
            live_frames: acc.live_frames,
            keepalive_frames: acc.keepalive_frames,
            capture_rejected: acc.capture_rejected,
            convert_failed: acc.convert_failed,
            convert: summarize_latency_us(&mut acc.convert_us),
        }
    }
}

/// Average + nearest-rank p95 of a latency window.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LatencySummary {
    pub samples: usize,
    pub avg_ms: f64,
    pub p95_ms: f64,
}

/// Summarizes microsecond samples (sorts in place). `None` when empty.
pub fn summarize_latency_us(samples: &mut [u32]) -> Option<LatencySummary> {
    if samples.is_empty() {
        return None;
    }
    samples.sort_unstable();
    let n = samples.len();
    let sum: u64 = samples.iter().map(|&v| u64::from(v)).sum();
    // Nearest-rank: ceil(0.95 * n), 1-based.
    let rank = (n * 95).div_ceil(100).clamp(1, n);
    Some(LatencySummary {
        samples: n,
        avg_ms: sum as f64 / n as f64 / 1_000.0,
        p95_ms: f64::from(samples[rank - 1]) / 1_000.0,
    })
}

/// `total / frames` (e.g. `qp_sum / frames_encoded`), `None` while no frames were counted.
pub fn per_frame_average(total: f64, frames: u64) -> Option<f64> {
    if frames > 0 {
        Some(total / frames as f64)
    } else {
        None
    }
}

/// Capture-side window counters (local sharer).
#[derive(Debug, Default, Clone, PartialEq)]
pub struct CaptureWindowSummary {
    pub live_frames: u64,
    pub keepalive_frames: u64,
    /// `NativeVideoSource::capture_frame` returned `false`.
    pub capture_rejected: u64,
    pub convert_failed: u64,
    pub convert: Option<LatencySummary>,
}

/// `MediaSource` (`kind == "video"`) counters: what WebRTC actually received from us.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct MediaSourceVideoSummary {
    pub frames: u32,
    pub frames_per_second: f64,
    pub width: u32,
    pub height: u32,
}

/// One outbound video RTP stream (simulcast layer) plus encoder / BWE state.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct OutboundVideoSummary {
    pub ssrc: u32,
    pub rid: String,
    pub width: u32,
    pub height: u32,
    pub frames_per_second: f64,
    pub frames_encoded: u32,
    pub frames_sent: u32,
    pub key_frames_encoded: u32,
    pub huge_frames_sent: u32,
    pub avg_qp: Option<f64>,
    pub avg_encode_ms: Option<f64>,
    pub target_bitrate_bps: f64,
    /// `none` / `bandwidth` / `cpu` / `other`.
    pub quality_limitation_reason: &'static str,
    /// Sorted `reason=seconds` pairs.
    pub quality_limitation_durations: String,
    pub quality_limitation_resolution_changes: u32,
    pub retransmitted_packets_sent: u64,
    pub nack_count: u32,
    pub pli_count: u32,
    pub fir_count: u32,
    pub encoder_implementation: String,
}

/// One `RemoteInboundRtp` report, kept per SSRC so audio and video loss are never summed.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct RemoteInboundSummary {
    pub ssrc: u32,
    pub kind: String,
    pub packets_lost: i64,
    pub fraction_lost: f64,
    pub rtt_ms: Option<u32>,
}

/// One inbound (viewer-side) remote video stream.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct InboundVideoSummary {
    pub ssrc: u32,
    pub frames_received: u64,
    pub frames_decoded: u32,
    pub frames_dropped: u32,
    pub frames_rendered: u32,
    pub key_frames_decoded: u32,
    pub pli_count: u32,
    pub nack_count: u32,
    pub fec_packets_received: u64,
    pub freeze_count: u32,
    pub total_freeze_duration_s: f64,
    pub avg_decode_ms: Option<f64>,
    pub decoder_implementation: String,
}

/// One structured ~5 s screenshare frame-drop snapshot.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct ScreenshareFrameDropSummary {
    pub capture: Option<CaptureWindowSummary>,
    pub media_source: Option<MediaSourceVideoSummary>,
    pub outbound_video: Vec<OutboundVideoSummary>,
    pub available_outgoing_bitrate_bps: Option<f64>,
    pub remote_inbound: Vec<RemoteInboundSummary>,
    pub inbound_video: Vec<InboundVideoSummary>,
}

/// Formats `quality_limitation_durations` deterministically (`bandwidth=0.40,cpu=0.00,...`).
pub fn format_quality_limitation_durations<'a, I>(durations: I) -> String
where
    I: IntoIterator<Item = (&'a String, &'a f64)>,
{
    let mut pairs: Vec<(&String, &f64)> = durations.into_iter().collect();
    pairs.sort_by(|a, b| a.0.cmp(b.0));
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v:.2}"))
        .collect::<Vec<_>>()
        .join(",")
}

fn fmt_opt_ms(v: Option<f64>) -> String {
    v.map_or_else(|| "-".to_owned(), |ms| format!("{ms:.2}"))
}

impl std::fmt::Display for CaptureWindowSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "live={} keepalive={} capture_rejected={} convert_failed={} convert_avg_ms={} convert_p95_ms={}",
            self.live_frames,
            self.keepalive_frames,
            self.capture_rejected,
            self.convert_failed,
            fmt_opt_ms(self.convert.map(|c| c.avg_ms)),
            fmt_opt_ms(self.convert.map(|c| c.p95_ms)),
        )
    }
}

impl std::fmt::Display for OutboundVideoSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ssrc={} rid={} {}x{}@{:.1} enc={} sent={} key={} huge={} qp={} enc_ms={} target_bps={:.0} ql={} ql_dur=[{}] ql_res_changes={} rtx={} nack={} pli={} fir={} impl={}",
            self.ssrc,
            if self.rid.is_empty() { "-" } else { &self.rid },
            self.width,
            self.height,
            self.frames_per_second,
            self.frames_encoded,
            self.frames_sent,
            self.key_frames_encoded,
            self.huge_frames_sent,
            fmt_opt_ms(self.avg_qp),
            fmt_opt_ms(self.avg_encode_ms),
            self.target_bitrate_bps,
            self.quality_limitation_reason,
            self.quality_limitation_durations,
            self.quality_limitation_resolution_changes,
            self.retransmitted_packets_sent,
            self.nack_count,
            self.pli_count,
            self.fir_count,
            if self.encoder_implementation.is_empty() { "-" } else { &self.encoder_implementation },
        )
    }
}

impl std::fmt::Display for RemoteInboundSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:ssrc={} lost={} frac_lost={:.3} rtt_ms={}",
            self.kind,
            self.ssrc,
            self.packets_lost,
            self.fraction_lost,
            self.rtt_ms
                .map_or_else(|| "-".to_owned(), |v| v.to_string()),
        )
    }
}

impl std::fmt::Display for InboundVideoSummary {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "ssrc={} recv={} dec={} drop={} rend={} key={} pli={} nack={} fec={} freezes={} freeze_s={:.2} dec_ms={} impl={}",
            self.ssrc,
            self.frames_received,
            self.frames_decoded,
            self.frames_dropped,
            self.frames_rendered,
            self.key_frames_decoded,
            self.pli_count,
            self.nack_count,
            self.fec_packets_received,
            self.freeze_count,
            self.total_freeze_duration_s,
            fmt_opt_ms(self.avg_decode_ms),
            if self.decoder_implementation.is_empty() { "-" } else { &self.decoder_implementation },
        )
    }
}

/// Joins displayable items with ` | `, or `-` when empty.
pub fn join_display<T: std::fmt::Display>(items: &[T]) -> String {
    if items.is_empty() {
        return "-".to_owned();
    }
    items
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(" | ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screenshare_capture_stats_window_counts_drops_and_latency_then_resets() {
        let stats = ScreenshareCaptureStats::default();
        for i in 1..=20u64 {
            stats.record_convert(Duration::from_micros(i * 1_000), i != 7);
            stats.record_capture(false, i % 10 != 0);
        }
        stats.record_capture(true, true);
        let w = stats.take_window();
        assert_eq!(w.live_frames, 20);
        assert_eq!(w.keepalive_frames, 1);
        assert_eq!(w.capture_rejected, 2);
        assert_eq!(w.convert_failed, 1);
        let conv = w.convert.expect("latency");
        assert_eq!(conv.samples, 20);
        assert!((conv.avg_ms - 10.5).abs() < 1e-9);
        assert!(
            (conv.p95_ms - 19.0).abs() < 1e-9,
            "nearest-rank p95 of 1..=20 ms is 19 ms"
        );
        // Window drained.
        assert_eq!(stats.take_window(), CaptureWindowSummary::default());
    }

    #[test]
    fn stats_log_gate_arms_then_emits_once_per_interval() {
        let base = Instant::now();
        let mut gate = StatsLogGate::new(SCREENSHARE_STATS_LOG_INTERVAL);
        assert!(!gate.should_emit(base), "first call only arms the window");
        assert!(!gate.should_emit(base + Duration::from_secs(4)));
        assert!(gate.should_emit(base + Duration::from_secs(5)));
        assert!(!gate.should_emit(base + Duration::from_secs(6)));
        assert!(gate.should_emit(base + Duration::from_secs(11)));
    }

    #[test]
    fn telemetry_helpers_handle_empty_windows_and_sort_quality_durations() {
        assert_eq!(summarize_latency_us(&mut []), None);
        assert_eq!(per_frame_average(10.0, 0), None);
        assert_eq!(per_frame_average(10.0, 4), Some(2.5));
        let mut d = std::collections::HashMap::new();
        d.insert("none".to_owned(), 4.5);
        d.insert("bandwidth".to_owned(), 0.25);
        d.insert("cpu".to_owned(), 0.0);
        assert_eq!(
            format_quality_limitation_durations(&d),
            "bandwidth=0.25,cpu=0.00,none=4.50"
        );
        assert_eq!(join_display::<RemoteInboundSummary>(&[]), "-");
    }

    #[test]
    fn aggregator_computes_1hz_bitrate_fps_loss_and_handles_reset() {
        let mut agg = TelemetryAggregator::new();

        let s0 = agg.update(
            RawTransportStats {
                timestamp_ms: 1_000,
                video_bytes_total: 100_000,
                audio_bytes_total: 10_000,
                video_frames_total: 60,
                packets_received_or_sent_total: 100,
                packets_lost_total: 1,
                active_video_codec: Some(VideoCodec::H264),
                active_resolution: Some((1920, 1080)),
                reported_fps: None,
                rtt_ms: Some(14),
                encoder_implementation: Some("VAAPI".to_owned()),
                ..Default::default()
            },
            Some(EncoderBackend::Vaapi),
            CallE2eeStatus::NegotiatingKeys {
                keys_installed: 1,
                expected_peers: 2,
            },
        );
        assert_eq!(s0.video_bitrate_kbps, 0);
        assert_eq!(s0.e2ee_status.tag(), "[E2EE: SYNCING]");

        // +750_000 video bytes in 1000 ms = 6000 kbps; +12_000 audio bytes = 96 kbps.
        // +60 frames = 60 fps; +2 lost / (98 + 2) = 2.0% loss.
        let s1 = agg.update(
            RawTransportStats {
                timestamp_ms: 2_000,
                video_bytes_total: 850_000,
                audio_bytes_total: 22_000,
                video_frames_total: 120,
                packets_received_or_sent_total: 198,
                packets_lost_total: 3,
                active_video_codec: Some(VideoCodec::H264),
                active_resolution: Some((1920, 1080)),
                reported_fps: None,
                rtt_ms: Some(14),
                encoder_implementation: Some("VAAPI".to_owned()),
                ..Default::default()
            },
            Some(EncoderBackend::Vaapi),
            CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 1,
            },
        );
        assert_eq!(s1.video_bitrate_kbps, 6000);
        assert_eq!(s1.audio_bitrate_kbps, 96);
        assert!((s1.fps - 60.0).abs() < 0.01);
        assert!((s1.packet_loss_pct - 2.0).abs() < 0.01);
        assert!(s1.e2ee_status.is_locked());

        let hud = s1.format_hud_line();
        assert_eq!(
            hud,
            "H.264 1920x1080@60 | 6096 kbps | RTT 14ms | LOSS 2.0% | VA-API | [E2EE: LOCKED]"
        );

        // Counter reset (smaller totals than prev) saturates cleanly at 0 instead of underflowing.
        let s2 = agg.update(
            RawTransportStats {
                timestamp_ms: 3_000,
                video_bytes_total: 500,
                audio_bytes_total: 100,
                video_frames_total: 1,
                packets_received_or_sent_total: 5,
                packets_lost_total: 0,
                active_video_codec: None,
                active_resolution: None,
                reported_fps: None,
                rtt_ms: None,
                encoder_implementation: None,
                ..Default::default()
            },
            None,
            CallE2eeStatus::Unencrypted,
        );
        assert_eq!(s2.video_bitrate_kbps, 0);
        assert_eq!(s2.audio_bitrate_kbps, 0);
        assert_eq!(
            s2.format_hud_line(),
            "AUDIO:OPUS | 0 kbps | RTT -- | LOSS 0.0% | OPUS | [E2EE: OFF]"
        );
    }

    #[test]
    fn hud_labels_software_impl_honestly_and_clear_video_zeros_baselines() {
        let t = CallTelemetry {
            video_codec: Some(VideoCodec::H264),
            resolution: Some((1920, 1080)),
            fps: 30.0,
            video_bitrate_kbps: 2400,
            audio_bitrate_kbps: 64,
            rtt_ms: Some(12),
            packet_loss_pct: 0.0,
            encoder_backend: Some(EncoderBackend::Nvenc),
            encoder_implementation: Some("SimulcastEncoderAdapter (OpenH264)".to_owned()),
            e2ee_status: CallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 1,
            },
            ..Default::default()
        };
        assert!(t.format_hud_line().contains("| CPU (SW) |"));
        assert!(is_software_encoder_implementation(Some("OpenH264")));
        assert!(!is_software_encoder_implementation(Some("NVENC")));

        let mut agg = TelemetryAggregator::new();
        agg.update(
            RawTransportStats {
                timestamp_ms: 1_000,
                video_bytes_total: 50_000,
                audio_bytes_total: 10_000,
                video_frames_total: 30,
                active_video_codec: Some(VideoCodec::H264),
                active_resolution: Some((1920, 1080)),
                reported_fps: Some(30.0),
                encoder_implementation: Some("OpenH264".to_owned()),
                ..Default::default()
            },
            Some(EncoderBackend::Software),
            CallE2eeStatus::Unencrypted,
        );
        agg.clear_video();
        let after_stop = agg.update(
            RawTransportStats {
                timestamp_ms: 2_000,
                audio_bytes_total: 22_000,
                ..Default::default()
            },
            None,
            CallE2eeStatus::Unencrypted,
        );
        assert_eq!(after_stop.video_codec, None);
        assert_eq!(after_stop.resolution, None);
        assert_eq!(after_stop.video_bitrate_kbps, 0);
        assert_eq!(after_stop.audio_bitrate_kbps, 96);
        assert_eq!(after_stop.freeze_count_delta, 0);
        assert_eq!(after_stop.total_freeze_duration_ms_delta, 0);
        assert!(!after_stop.bandwidth_limited);
    }

    #[test]
    fn telemetry_aggregator_tracks_freeze_deltas_and_bandwidth_limitation() {
        let mut agg = TelemetryAggregator::new();
        let s0 = agg.update(
            RawTransportStats {
                timestamp_ms: 1_000,
                freeze_count_total: 1,
                total_freeze_duration_ms_total: 250,
                bandwidth_limited: false,
                ..Default::default()
            },
            Some(EncoderBackend::Nvenc),
            CallE2eeStatus::Unencrypted,
        );
        assert_eq!(s0.freeze_count_delta, 0);
        assert!(!s0.bandwidth_limited);

        let s1 = agg.update(
            RawTransportStats {
                timestamp_ms: 2_000,
                freeze_count_total: 3,
                total_freeze_duration_ms_total: 900,
                bandwidth_limited: true,
                ..Default::default()
            },
            Some(EncoderBackend::Nvenc),
            CallE2eeStatus::Unencrypted,
        );
        assert_eq!(s1.freeze_count_delta, 2);
        assert_eq!(s1.total_freeze_duration_ms_delta, 650);
        assert!(s1.bandwidth_limited);
    }
}
