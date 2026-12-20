//! Live 1 Hz call telemetry snapshots, delta bitrate/loss calculation, and monospace HUD formatting.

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
                    .unwrap_or_else(|| (delta_frames as f64 * 1000.0 / dt_ms as f64) as f32);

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

#[cfg(test)]
mod tests {
    use super::*;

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
