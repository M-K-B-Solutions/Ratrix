//! Granular screenshare video presets, bitrate validation, and `HardwareProbe` encoder filtering.

use ratrix_media::{
    software_fallback_encoder, DualShareConfig, EncoderBackend, EncoderCapability,
    HardwareCapabilities, ScreenshareAudioFilter, VideoCodec,
};
use serde::{Deserialize, Serialize};

use crate::error::RtcValidationError;

/// Minimum allowed screenshare video max bitrate (`250 kbps`).
pub const MIN_SCREENSHARE_BITRATE_BPS: u64 = 250_000;

/// Maximum allowed screenshare video max bitrate (`25 Mbps`).
pub const MAX_SCREENSHARE_BITRATE_BPS: u64 = 25_000_000;

/// Selectable screenshare target resolution presets (`SPEC.md` §4.4).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ResolutionPreset {
    P720,
    #[default]
    P1080,
    P1440,
    Native,
}

impl ResolutionPreset {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::P720 => "720p",
            Self::P1080 => "1080p",
            Self::P1440 => "1440p",
            Self::Native => "Native",
        }
    }

    #[inline]
    pub const fn max_bounds(self) -> Option<(u32, u32)> {
        match self {
            Self::P720 => Some((1280, 720)),
            Self::P1080 => Some((1920, 1080)),
            Self::P1440 => Some((2560, 1440)),
            Self::Native => None,
        }
    }

    /// Total pixel-area budget for this resolution preset (used by tight-packed Dual-App canvases
    /// such as `2560x720` or `2304x896` so wide/tall split streams stay crisp without squashing).
    #[inline]
    pub const fn pixel_budget(self) -> Option<u64> {
        match self.max_bounds() {
            Some((w, h)) => Some((w as u64) * (h as u64)),
            None => None,
        }
    }

    /// Computes aspect-preserving, even-aligned output dimensions without upscaling `src`,
    /// scaling only when `src_width * src_height` exceeds `max_pixels`.
    ///
    /// Preserves tight-packed Dual-App frames (e.g. `2560x720` = `1.84M` px <= `1080p`'s `2.07M` px
    /// budget) at 1:1 instead of clamping width to `1920` and squashing to `1920x540`.
    pub fn compute_output_dimensions_for_pixel_budget(
        src_width: u32,
        src_height: u32,
        max_pixels: Option<u64>,
    ) -> (u32, u32) {
        let src_w = round_down_even(src_width.max(2));
        let src_h = round_down_even(src_height.max(2));
        let Some(budget) = max_pixels.filter(|&b| b >= 4) else {
            return (src_w, src_h);
        };
        let src_pixels = u64::from(src_w).saturating_mul(u64::from(src_h));
        if src_pixels <= budget {
            return (src_w, src_h);
        }
        let scale = (budget as f64 / src_pixels as f64).sqrt();
        let mut out_w = round_down_even(((f64::from(src_w) * scale).floor() as u32).max(2));
        let mut out_h = round_down_even(((f64::from(src_h) * scale).floor() as u32).max(2));
        while u64::from(out_w).saturating_mul(u64::from(out_h)) > budget && (out_w > 2 || out_h > 2)
        {
            if out_w >= out_h && out_w > 2 {
                out_w -= 2;
            } else if out_h > 2 {
                out_h -= 2;
            }
        }
        (out_w, out_h)
    }

    /// Computes aspect-preserving, even-aligned output dimensions without upscaling `src`.
    pub fn compute_output_dimensions(self, src_width: u32, src_height: u32) -> (u32, u32) {
        Self::compute_output_dimensions_for_bounds(src_width, src_height, self.max_bounds())
    }

    /// Computes aspect-preserving, even-aligned output dimensions without upscaling `src` for
    /// an explicit optional `(max_w, max_h)` cap (`None` = native dimensions).
    pub fn compute_output_dimensions_for_bounds(
        src_width: u32,
        src_height: u32,
        max_bounds: Option<(u32, u32)>,
    ) -> (u32, u32) {
        let src_w = round_down_even(src_width.max(2));
        let src_h = round_down_even(src_height.max(2));

        let Some((max_w, max_h)) = max_bounds else {
            return (src_w, src_h);
        };

        if src_w <= max_w && src_h <= max_h {
            return (src_w, src_h);
        }

        // Preserve aspect ratio within (max_w, max_h) using exact integer comparison.
        let lhs = u64::from(src_w) * u64::from(max_h);
        let rhs = u64::from(max_w) * u64::from(src_h);

        let (scaled_w, scaled_h) = if lhs >= rhs {
            let h = ((u64::from(src_h) * u64::from(max_w)) / u64::from(src_w)) as u32;
            (max_w, h)
        } else {
            let w = ((u64::from(src_w) * u64::from(max_h)) / u64::from(src_h)) as u32;
            (w, max_h)
        };

        (
            round_down_even(scaled_w.max(2)),
            round_down_even(scaled_h.max(2)),
        )
    }
}

#[inline]
const fn round_down_even(v: u32) -> u32 {
    let even = v & !1;
    if even < 2 {
        2
    } else {
        even
    }
}

/// Selectable screenshare frame rate presets (`SPEC.md` §4.4).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FrameRatePreset {
    Fps15 = 15,
    #[default]
    Fps30 = 30,
    Fps60 = 60,
}

impl FrameRatePreset {
    #[inline]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    #[inline]
    pub const fn as_f64(self) -> f64 {
        (self as u32) as f64
    }
}

/// Recommended starting bitrate for a `(ResolutionPreset, FrameRatePreset)` pair.
#[inline]
pub const fn default_bitrate_bps(resolution: ResolutionPreset, fps: FrameRatePreset) -> u64 {
    match (resolution, fps) {
        (ResolutionPreset::P720, FrameRatePreset::Fps15) => 1_200_000,
        (ResolutionPreset::P720, FrameRatePreset::Fps30) => 2_200_000,
        (ResolutionPreset::P720, FrameRatePreset::Fps60) => 3_500_000,
        (ResolutionPreset::P1080, FrameRatePreset::Fps15) => 2_500_000,
        (ResolutionPreset::P1080, FrameRatePreset::Fps30) => 4_500_000,
        (ResolutionPreset::P1080, FrameRatePreset::Fps60) => 6_500_000,
        (ResolutionPreset::P1440, FrameRatePreset::Fps15) => 4_000_000,
        (ResolutionPreset::P1440, FrameRatePreset::Fps30) => 7_000_000,
        (ResolutionPreset::P1440, FrameRatePreset::Fps60) => 10_000_000,
        (ResolutionPreset::Native, FrameRatePreset::Fps15) => 5_000_000,
        (ResolutionPreset::Native, FrameRatePreset::Fps30) => 8_000_000,
        (ResolutionPreset::Native, FrameRatePreset::Fps60) => 12_000_000,
    }
}

/// User-selected screenshare encoding and audio capture options.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScreenshareConfig {
    pub codec: VideoCodec,
    pub resolution: ResolutionPreset,
    pub fps: FrameRatePreset,
    pub max_bitrate_bps: u64,
    pub simulcast: bool,
    pub preferred_backend: Option<EncoderBackend>,
    pub include_system_audio: bool,
    #[serde(default)]
    pub capture_source_id: Option<String>,
    #[serde(default)]
    pub audio_source_id: Option<String>,
    /// Per-app selective screenshare audio filter (`ExcludeApps` / `IncludeApps`), live-updatable
    /// mid-stream without restarting video capture or encoding.
    #[serde(default)]
    pub audio_filter: ScreenshareAudioFilter,
    /// When `true` (used by opt-in synthetic performance benchmarks), instructs WebRTC to
    /// preserve both resolution and framerate (`MaintainFramerateAndResolution`) instead of
    /// scaling resolution down under transient BWE ramp-up or bandwidth-limitation probes.
    #[serde(default)]
    pub preserve_resolution: bool,
    /// Optional Dual-App simultaneous screenshare configuration (`enabled == false` keeps the
    /// exact zero-overhead single-source direct capture path).
    #[serde(default)]
    pub dual_share: DualShareConfig,
}

impl Default for ScreenshareConfig {
    fn default() -> Self {
        Self {
            codec: VideoCodec::H264,
            resolution: ResolutionPreset::P1080,
            fps: FrameRatePreset::Fps30,
            max_bitrate_bps: default_bitrate_bps(ResolutionPreset::P1080, FrameRatePreset::Fps30),
            simulcast: false,
            preferred_backend: None,
            include_system_audio: true,
            capture_source_id: None,
            audio_source_id: None,
            audio_filter: ScreenshareAudioFilter::default(),
            preserve_resolution: false,
            dual_share: DualShareConfig::default(),
        }
    }
}

/// Validated screenshare configuration resolved against the host's [`HardwareCapabilities`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedScreensharePlan {
    pub config: ScreenshareConfig,
    pub selected_encoder: EncoderCapability,
    pub fallback_reason: Option<String>,
}

/// Classification of how an in-flight `UpdateScreenshare` plan change must be applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenshareUpdateKind {
    /// Only resolution, FPS, and/or per-app audio filter / dual layout changed (or no parameters
    /// changed): update the live `ratrix-screen-encode` worker, dual compositor, and/or live audio
    /// filter in place without tearing down OS capture or republishing video.
    LiveResolutionOrFpsOnly,
    /// Only the per-app `audio_filter` changed (resolution, FPS, and dual layout unchanged):
    /// update the active audio capture filter in place without touching video capture, encoder,
    /// or track.
    LiveAudioFilterOnly,
    /// Only Dual-App compositor layout / focus mode / slot swap changed while Dual-App mode is
    /// active: update the live `ratrix-dual-comp` thread atomically with ZERO capture teardown,
    /// ZERO encoder restart, and ZERO WebRTC track renegotiation.
    LiveDualLayoutOnly,
    /// Codec, encoder backend, bitrate, capture/audio source, `include_system_audio`, dual-share
    /// enabled toggle, dual-share capture slot targets, or simulcast changed: requires full
    /// capture + LiveKit track restart/republish.
    RequiresRestart,
}

/// Determines whether transitioning from `current` to `next` can update the live encode worker,
/// dual compositor, and/or live audio filter in place or requires tearing down and republishing.
pub fn classify_screenshare_update(
    current: &ResolvedScreensharePlan,
    next: &ResolvedScreensharePlan,
) -> ScreenshareUpdateKind {
    let cur = &current.config;
    let nxt = &next.config;
    let same_codec = cur.codec == nxt.codec;
    let same_backend = current.selected_encoder.backend == next.selected_encoder.backend;
    let same_bitrate = cur.max_bitrate_bps == nxt.max_bitrate_bps;
    let same_capture_source = cur.capture_source_id == nxt.capture_source_id;
    let same_audio_source = cur.audio_source_id == nxt.audio_source_id;
    let same_system_audio = cur.include_system_audio == nxt.include_system_audio;
    let same_simulcast = cur.simulcast == nxt.simulcast;
    let same_preserve_resolution = cur.preserve_resolution == nxt.preserve_resolution;
    let same_dual_mode = cur.dual_share.enabled == nxt.dual_share.enabled;
    let same_dual_targets = !cur.dual_share.enabled
        || (cur.dual_share.slot_a_target_id == nxt.dual_share.slot_a_target_id
            && cur.dual_share.slot_b_target_id == nxt.dual_share.slot_b_target_id);

    if same_codec
        && same_backend
        && same_bitrate
        && same_capture_source
        && same_audio_source
        && same_system_audio
        && same_simulcast
        && same_preserve_resolution
        && same_dual_mode
        && same_dual_targets
    {
        let same_video_dims = cur.resolution == nxt.resolution && cur.fps == nxt.fps;
        let same_audio_filter = cur.audio_filter.sanitized() == nxt.audio_filter.sanitized();
        let same_dual_layout = !cur.dual_share.enabled
            || (cur.dual_share.layout == nxt.dual_share.layout
                && cur.dual_share.focus_mode == nxt.dual_share.focus_mode
                && cur.dual_share.swapped == nxt.dual_share.swapped);
        if same_video_dims && same_audio_filter && !same_dual_layout {
            ScreenshareUpdateKind::LiveDualLayoutOnly
        } else if same_video_dims && !same_audio_filter && same_dual_layout {
            ScreenshareUpdateKind::LiveAudioFilterOnly
        } else {
            ScreenshareUpdateKind::LiveResolutionOrFpsOnly
        }
    } else {
        ScreenshareUpdateKind::RequiresRestart
    }
}

/// Filters host [`HardwareCapabilities`] to encoders that actually support `codec`.
#[inline]
pub fn compatible_backends_for_codec(
    caps: &HardwareCapabilities,
    codec: VideoCodec,
) -> Vec<&EncoderCapability> {
    caps.available_encoders_for_codec(codec)
}

/// Reconciles OS hardware probe output against the active RTC runtime's compiled/available
/// encoder backends (for example, marking NVENC unavailable when `libwebrtc` was built without
/// CUDA headers, and intersecting Linux VA-API and Windows Media Foundation codecs to `H.264`
/// only).
pub fn reconcile_hardware_with_runtime_encoders(
    mut caps: HardwareCapabilities,
    runtime_backends: &[EncoderBackend],
) -> HardwareCapabilities {
    for enc in &mut caps.encoders {
        if enc.is_hardware {
            if !runtime_backends.contains(&enc.backend) {
                enc.available = false;
            } else if matches!(
                enc.backend,
                EncoderBackend::Vaapi | EncoderBackend::MediaFoundation
            ) {
                enc.supported_codecs.retain(|c| *c == VideoCodec::H264);
                if enc.supported_codecs.is_empty() {
                    enc.available = false;
                }
            }
        }
    }

    let has_software = caps
        .encoders
        .iter()
        .any(|e| e.backend == EncoderBackend::Software && e.available);
    if !has_software {
        caps.encoders.push(software_fallback_encoder());
    }
    caps
}

/// Validates bitrate bounds and resolves the active hardware/software encoder backend for `config`.
///
/// Rejects codecs unsupported by the reconciled hardware/runtime (e.g. `AV1` on Turing GTX 1650 SUPER).
/// If the user's `preferred_backend` is unavailable or does not support `config.codec`, falls back
/// deterministically via `HardwareCapabilities::select_encoder` and records a human-readable
/// `fallback_reason` for the telemetry/encoder rack UI.
pub fn validate_screenshare_config(
    config: &ScreenshareConfig,
    caps: &HardwareCapabilities,
) -> Result<ResolvedScreensharePlan, RtcValidationError> {
    if !(MIN_SCREENSHARE_BITRATE_BPS..=MAX_SCREENSHARE_BITRATE_BPS)
        .contains(&config.max_bitrate_bps)
    {
        return Err(RtcValidationError::InvalidBitrate {
            bitrate_bps: config.max_bitrate_bps,
            min_bps: MIN_SCREENSHARE_BITRATE_BPS,
            max_bps: MAX_SCREENSHARE_BITRATE_BPS,
        });
    }

    if !caps.is_codec_selectable(config.codec) {
        return Err(RtcValidationError::NoCompatibleEncoder {
            codec: config.codec.label().to_owned(),
        });
    }

    let selected_encoder = caps.select_encoder(config.preferred_backend, config.codec);
    if !selected_encoder.supported_codecs.contains(&config.codec) {
        return Err(RtcValidationError::NoCompatibleEncoder {
            codec: config.codec.label().to_owned(),
        });
    }

    let fallback_reason = match config.preferred_backend {
        Some(pref) if pref != selected_encoder.backend => Some(format!(
            "{} is unavailable for {}; fell back to {}",
            pref.display_label(),
            config.codec.label(),
            selected_encoder.display_name
        )),
        _ => None,
    };

    if let Some(ref reason) = fallback_reason {
        tracing::warn!(
            preferred = ?config.preferred_backend,
            selected = ?selected_encoder.backend,
            codec = config.codec.label(),
            reason = %reason,
            "Screenshare encoder fallback applied"
        );
    }
    tracing::info!(
        backend = ?selected_encoder.backend,
        encoder = %selected_encoder.display_name,
        codec = config.codec.label(),
        resolution = config.resolution.label(),
        fps = config.fps.as_u32(),
        bitrate_bps = config.max_bitrate_bps,
        "Resolved screenshare encoder plan"
    );

    Ok(ResolvedScreensharePlan {
        config: config.clone(),
        selected_encoder,
        fallback_reason,
    })
}

/// Builds a CPU [`EncoderBackend::Software`] fallback plan when a hardware encoder backend
/// (`Nvenc`, `Vaapi`, `MediaFoundation`) fails at publish/runtime.
///
/// Returns `None` if `plan` already uses `Software` or if the requested codec (such as `AV1`)
/// is not supported by the software fallback encoder.
pub fn build_software_fallback_plan(
    plan: &ResolvedScreensharePlan,
    failure_reason: &str,
) -> Option<ResolvedScreensharePlan> {
    if plan.selected_encoder.backend == EncoderBackend::Software {
        return None;
    }
    let sw = software_fallback_encoder();
    if !sw.supported_codecs.contains(&plan.config.codec) {
        return None;
    }
    let detail = failure_reason.trim();
    let reason = if detail.is_empty() {
        format!(
            "{} failed at runtime for {}; fell back to {}",
            plan.selected_encoder.display_name,
            plan.config.codec.label(),
            sw.display_name
        )
    } else {
        format!(
            "{} failed at runtime for {} ({detail}); fell back to {}",
            plan.selected_encoder.display_name,
            plan.config.codec.label(),
            sw.display_name
        )
    };
    Some(ResolvedScreensharePlan {
        config: plan.config.clone(),
        selected_encoder: sw,
        fallback_reason: Some(reason),
    })
}

#[cfg(test)]
mod tests {
    use ratrix_media::{
        encoder_tradeoff_description, software_fallback_encoder, GpuClass, GpuInfo, GpuVendor,
    };

    use super::*;

    fn sample_caps() -> HardwareCapabilities {
        HardwareCapabilities {
            gpus: vec![
                GpuInfo {
                    id: "igpu".to_owned(),
                    name: "Intel UHD".to_owned(),
                    vendor: GpuVendor::Intel,
                    vendor_id: 0x8086,
                    device_id: 1,
                    class: GpuClass::Integrated,
                    dedicated_vram_mb: Some(0),
                    driver_name: Some("i915".to_owned()),
                    render_node: Some("/dev/dri/renderD128".to_owned()),
                },
                GpuInfo {
                    id: "dgpu".to_owned(),
                    name: "RTX 3070".to_owned(),
                    vendor: GpuVendor::Nvidia,
                    vendor_id: 0x10de,
                    device_id: 2,
                    class: GpuClass::Discrete,
                    dedicated_vram_mb: Some(8192),
                    driver_name: Some("nvidia".to_owned()),
                    render_node: Some("/dev/dri/renderD129".to_owned()),
                },
            ],
            encoders: vec![
                EncoderCapability {
                    backend: EncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(GpuClass::Discrete),
                    supported_codecs: vec![VideoCodec::H264],
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::Nvenc,
                        Some(GpuClass::Discrete),
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: true,
                },
                EncoderCapability {
                    backend: EncoderBackend::Vaapi,
                    display_name: "Intel VA-API".to_owned(),
                    gpu_id: Some("igpu".to_owned()),
                    gpu_class: Some(GpuClass::Integrated),
                    supported_codecs: vec![VideoCodec::H264, VideoCodec::Vp9],
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::Vaapi,
                        Some(GpuClass::Integrated),
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: true,
                },
                software_fallback_encoder(),
            ],
            ..Default::default()
        }
    }

    #[test]
    fn bitrate_bounds_and_codec_compatibility_filtering() {
        let caps = sample_caps();

        let low = ScreenshareConfig {
            max_bitrate_bps: 100_000,
            ..Default::default()
        };
        assert!(matches!(
            validate_screenshare_config(&low, &caps),
            Err(RtcValidationError::InvalidBitrate { .. })
        ));

        let high = ScreenshareConfig {
            max_bitrate_bps: 40_000_000,
            ..Default::default()
        };
        assert!(matches!(
            validate_screenshare_config(&high, &caps),
            Err(RtcValidationError::InvalidBitrate { .. })
        ));

        assert_eq!(
            compatible_backends_for_codec(&caps, VideoCodec::H264).len(),
            3
        );
        assert_eq!(
            compatible_backends_for_codec(&caps, VideoCodec::Vp9).len(),
            2
        );
        assert!(compatible_backends_for_codec(&caps, VideoCodec::Av1).is_empty());
    }

    #[test]
    fn fallback_reason_recorded_when_preferred_encoder_lacks_codec() {
        let caps = sample_caps();

        // Guard 1: NVENC lacks VP9 -> clean fallback to available VA-API/Software with explanation.
        let cfg = ScreenshareConfig {
            codec: VideoCodec::Vp9,
            preferred_backend: Some(EncoderBackend::Nvenc),
            ..Default::default()
        };
        let plan = validate_screenshare_config(&cfg, &caps).expect("should fall back to vaapi");
        assert_eq!(plan.selected_encoder.backend, EncoderBackend::Vaapi);
        assert!(plan.fallback_reason.is_some());

        // AV1 without AV1 hardware must be rejected instead of falling back to CPU.
        let av1_cfg = ScreenshareConfig {
            codec: VideoCodec::Av1,
            preferred_backend: None,
            ..Default::default()
        };
        assert!(matches!(
            validate_screenshare_config(&av1_cfg, &caps),
            Err(RtcValidationError::NoCompatibleEncoder { .. })
        ));

        // Preferred NVENC + H.264 matches directly with no fallback notice.
        let ok_cfg = ScreenshareConfig {
            codec: VideoCodec::H264,
            preferred_backend: Some(EncoderBackend::Nvenc),
            ..Default::default()
        };
        let ok_plan = validate_screenshare_config(&ok_cfg, &caps).expect("nvenc supports h264");
        assert_eq!(ok_plan.selected_encoder.backend, EncoderBackend::Nvenc);
        assert!(ok_plan.fallback_reason.is_none());
    }

    #[test]
    fn gtx_1650_super_reconciliation_disables_unavailable_hw_and_rejects_av1() {
        let raw_caps = HardwareCapabilities {
            gpus: vec![GpuInfo {
                id: "dgpu".to_owned(),
                name: "NVIDIA GeForce GTX 1650 SUPER".to_owned(),
                vendor: GpuVendor::Nvidia,
                vendor_id: 0x10de,
                device_id: 0x2187,
                class: GpuClass::Discrete,
                dedicated_vram_mb: Some(4096),
                driver_name: Some("nvidia".to_owned()),
                render_node: Some("/dev/dri/renderD128".to_owned()),
            }],
            encoders: vec![
                EncoderCapability {
                    backend: EncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC (GeForce GTX 1650 SUPER)".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(GpuClass::Discrete),
                    supported_codecs: vec![VideoCodec::H264],
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::Nvenc,
                        Some(GpuClass::Discrete),
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: true,
                },
                EncoderCapability {
                    backend: EncoderBackend::Vaapi,
                    display_name: "VA-API".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(GpuClass::Discrete),
                    supported_codecs: vec![VideoCodec::H264, VideoCodec::Vp9],
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::Vaapi,
                        Some(GpuClass::Discrete),
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: true,
                },
                software_fallback_encoder(),
            ],
            ..Default::default()
        };

        // Runtime without CUDA/VAAPI exposes Software only -> HW encoders marked unavailable.
        let sw_only =
            reconcile_hardware_with_runtime_encoders(raw_caps.clone(), &[EncoderBackend::Software]);
        assert!(!sw_only.has_hardware_codec(VideoCodec::H264));
        assert!(!sw_only.is_codec_selectable(VideoCodec::Av1));
        assert_eq!(
            sw_only.selectable_screenshare_codecs(),
            vec![VideoCodec::H264, VideoCodec::Vp8, VideoCodec::Vp9]
        );
        assert!(matches!(
            validate_screenshare_config(
                &ScreenshareConfig {
                    codec: VideoCodec::Av1,
                    ..Default::default()
                },
                &sw_only,
            ),
            Err(RtcValidationError::NoCompatibleEncoder { .. })
        ));
        let h264_plan = validate_screenshare_config(&ScreenshareConfig::default(), &sw_only)
            .expect("h264 falls back to software");
        assert_eq!(h264_plan.selected_encoder.backend, EncoderBackend::Software);

        // Runtime advertising VA-API keeps VA-API H.264 only (no VA-API VP9/AV1).
        let with_vaapi = reconcile_hardware_with_runtime_encoders(
            raw_caps,
            &[EncoderBackend::Vaapi, EncoderBackend::Software],
        );
        let vaapi_enc = with_vaapi
            .available_encoders()
            .into_iter()
            .find(|e| e.backend == EncoderBackend::Vaapi)
            .expect("vaapi enabled");
        assert_eq!(vaapi_enc.supported_codecs, vec![VideoCodec::H264]);
        assert!(!with_vaapi.is_codec_selectable(VideoCodec::Av1));
    }

    #[test]
    fn resolution_presets_preserve_aspect_and_even_dimensions_without_upscale() {
        // 4K 16:9 -> 1080p
        assert_eq!(
            ResolutionPreset::P1080.compute_output_dimensions(3840, 2160),
            (1920, 1080)
        );
        // 3440x1440 ultrawide -> 1080p bounded width 1920
        let (w, h) = ResolutionPreset::P1080.compute_output_dimensions(3440, 1440);
        assert_eq!(w, 1920);
        assert_eq!(h % 2, 0);
        assert!(h <= 1080);

        // Smaller source is never upscaled; odd dimensions rounded down to even.
        assert_eq!(
            ResolutionPreset::P1440.compute_output_dimensions(1281, 721),
            (1280, 720)
        );
        assert_eq!(
            ResolutionPreset::Native.compute_output_dimensions(2561, 1441),
            (2560, 1440)
        );
    }

    #[test]
    fn runtime_software_fallback_plan_converts_failed_hw_h264_and_rejects_av1() {
        let caps = sample_caps();

        // 1. Hardware NVENC H.264 runtime failure falls back cleanly to Software with reason.
        let nvenc_plan = validate_screenshare_config(
            &ScreenshareConfig {
                codec: VideoCodec::H264,
                preferred_backend: Some(EncoderBackend::Nvenc),
                ..Default::default()
            },
            &caps,
        )
        .expect("nvenc h264 plan");
        assert_eq!(nvenc_plan.selected_encoder.backend, EncoderBackend::Nvenc);

        let sw_fallback = build_software_fallback_plan(&nvenc_plan, "NVENC session limit exceeded")
            .expect("should fall back to software");
        assert_eq!(
            sw_fallback.selected_encoder.backend,
            EncoderBackend::Software
        );
        assert_eq!(sw_fallback.config.codec, VideoCodec::H264);
        let reason = sw_fallback
            .fallback_reason
            .as_deref()
            .expect("fallback reason must be populated");
        assert!(reason.contains("NVENC"));
        assert!(reason.contains("NVENC session limit exceeded"));

        // 2. Already on Software -> no further fallback.
        assert!(build_software_fallback_plan(&sw_fallback, "already sw").is_none());

        // 3. Hardware AV1 never silently falls back to CPU Software.
        let av1_hw_plan = ResolvedScreensharePlan {
            config: ScreenshareConfig {
                codec: VideoCodec::Av1,
                preferred_backend: Some(EncoderBackend::Nvenc),
                ..Default::default()
            },
            selected_encoder: EncoderCapability {
                backend: EncoderBackend::Nvenc,
                display_name: "NVIDIA NVENC".to_owned(),
                gpu_id: Some("dgpu".to_owned()),
                gpu_class: Some(GpuClass::Discrete),
                supported_codecs: vec![VideoCodec::H264, VideoCodec::Av1],
                vram_fps_tradeoff: "hw".to_owned(),
                is_hardware: true,
                available: true,
            },
            fallback_reason: None,
        };
        assert!(build_software_fallback_plan(&av1_hw_plan, "hw av1 init failed").is_none());
    }

    #[test]
    fn media_foundation_reconciles_to_h264_only_ranks_between_nvenc_and_software() {
        let dual_gpu_windows_caps = HardwareCapabilities {
            gpus: vec![
                GpuInfo {
                    id: "igpu".to_owned(),
                    name: "AMD Radeon Graphics".to_owned(),
                    vendor: GpuVendor::Amd,
                    vendor_id: 0x1002,
                    device_id: 1,
                    class: GpuClass::Integrated,
                    dedicated_vram_mb: Some(512),
                    driver_name: None,
                    render_node: None,
                },
                GpuInfo {
                    id: "dgpu".to_owned(),
                    name: "NVIDIA GeForce RTX 4060".to_owned(),
                    vendor: GpuVendor::Nvidia,
                    vendor_id: 0x10de,
                    device_id: 2,
                    class: GpuClass::Discrete,
                    dedicated_vram_mb: Some(8192),
                    driver_name: None,
                    render_node: None,
                },
            ],
            encoders: vec![
                EncoderCapability {
                    backend: EncoderBackend::MediaFoundation,
                    display_name: EncoderBackend::MediaFoundation.display_label().to_owned(),
                    gpu_id: Some("igpu".to_owned()),
                    gpu_class: Some(GpuClass::Integrated),
                    supported_codecs: vec![VideoCodec::H264, VideoCodec::Vp9, VideoCodec::Av1],
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::MediaFoundation,
                        Some(GpuClass::Integrated),
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: true,
                },
                EncoderCapability {
                    backend: EncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC (GeForce RTX 4060)".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(GpuClass::Discrete),
                    supported_codecs: vec![VideoCodec::H264],
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::Nvenc,
                        Some(GpuClass::Discrete),
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: true,
                },
                software_fallback_encoder(),
            ],
            ..Default::default()
        };

        // 1. When runtime reports both NVENC and MediaFoundation, MediaFoundation is filtered
        //    strictly to H.264 (never advertising unimplemented MF VP9/AV1) and ranks below
        //    NVENC and above Software.
        let both = reconcile_hardware_with_runtime_encoders(
            dual_gpu_windows_caps.clone(),
            &[
                EncoderBackend::Nvenc,
                EncoderBackend::MediaFoundation,
                EncoderBackend::Software,
            ],
        );
        let ordered_backends: Vec<EncoderBackend> = both
            .available_encoders()
            .into_iter()
            .map(|e| e.backend)
            .collect();
        assert_eq!(
            ordered_backends,
            vec![
                EncoderBackend::Nvenc,
                EncoderBackend::MediaFoundation,
                EncoderBackend::Software,
            ]
        );
        let mf_enc = both
            .available_encoders()
            .into_iter()
            .find(|e| e.backend == EncoderBackend::MediaFoundation)
            .expect("MediaFoundation should remain available for H.264");
        assert_eq!(mf_enc.supported_codecs, vec![VideoCodec::H264]);
        assert!(!both.is_codec_selectable(VideoCodec::Av1));
        assert_eq!(
            both.select_encoder(None, VideoCodec::H264).backend,
            EncoderBackend::Nvenc
        );
        assert_eq!(
            both.select_encoder(Some(EncoderBackend::MediaFoundation), VideoCodec::H264)
                .backend,
            EncoderBackend::MediaFoundation
        );

        // 2. On an AMD/Intel Windows host (MediaFoundation + Software only), MediaFoundation
        //    outranks Software for H.264 while VP9 falls back to Software and AV1 is rejected.
        let mf_only = reconcile_hardware_with_runtime_encoders(
            dual_gpu_windows_caps.clone(),
            &[EncoderBackend::MediaFoundation, EncoderBackend::Software],
        );
        assert_eq!(
            mf_only.select_encoder(None, VideoCodec::H264).backend,
            EncoderBackend::MediaFoundation
        );
        assert_eq!(
            mf_only.select_encoder(None, VideoCodec::Vp9).backend,
            EncoderBackend::Software
        );
        assert!(!mf_only.is_codec_selectable(VideoCodec::Av1));

        // 3. On an NVIDIA-only runtime (no MediaFoundation emitted by video_encoder_backend_list),
        //    MediaFoundation MUST NOT false-activate.
        let nvenc_only = reconcile_hardware_with_runtime_encoders(
            dual_gpu_windows_caps,
            &[EncoderBackend::Nvenc, EncoderBackend::Software],
        );
        let nvenc_only_backends: Vec<EncoderBackend> = nvenc_only
            .available_encoders()
            .into_iter()
            .map(|e| e.backend)
            .collect();
        assert_eq!(
            nvenc_only_backends,
            vec![EncoderBackend::Nvenc, EncoderBackend::Software]
        );
        assert!(nvenc_only
            .available_encoders()
            .into_iter()
            .all(|e| e.backend != EncoderBackend::MediaFoundation));
    }

    #[test]
    fn classify_screenshare_update_distinguishes_live_res_fps_from_restart_triggers() {
        let caps = sample_caps();
        let base_cfg = ScreenshareConfig {
            codec: VideoCodec::H264,
            resolution: ResolutionPreset::P1080,
            fps: FrameRatePreset::Fps30,
            max_bitrate_bps: 4_500_000,
            simulcast: false,
            preferred_backend: Some(EncoderBackend::Nvenc),
            include_system_audio: true,
            capture_source_id: Some("monitor-1".to_owned()),
            audio_source_id: Some("system-loopback".to_owned()),
            audio_filter: ScreenshareAudioFilter::default(),
            preserve_resolution: false,
            dual_share: Default::default(),
        };
        let base = validate_screenshare_config(&base_cfg, &caps).expect("base plan");

        // Audio filter changes MUST stay live-only and never trigger a video restart.
        let filter_only = validate_screenshare_config(
            &ScreenshareConfig {
                audio_filter: ScreenshareAudioFilter::include(["firefox", "spotify"]),
                ..base_cfg.clone()
            },
            &caps,
        )
        .unwrap();
        assert_eq!(
            classify_screenshare_update(&base, &filter_only),
            ScreenshareUpdateKind::LiveAudioFilterOnly
        );

        let res_and_filter = validate_screenshare_config(
            &ScreenshareConfig {
                resolution: ResolutionPreset::P720,
                audio_filter: ScreenshareAudioFilter::exclude(["discord"]),
                ..base_cfg.clone()
            },
            &caps,
        )
        .unwrap();
        assert_eq!(
            classify_screenshare_update(&base, &res_and_filter),
            ScreenshareUpdateKind::LiveResolutionOrFpsOnly
        );

        // Resolution-only, FPS-only, and combined resolution+FPS updates stay live in place.
        let res_only = validate_screenshare_config(
            &ScreenshareConfig {
                resolution: ResolutionPreset::P720,
                ..base_cfg.clone()
            },
            &caps,
        )
        .unwrap();
        assert_eq!(
            classify_screenshare_update(&base, &res_only),
            ScreenshareUpdateKind::LiveResolutionOrFpsOnly
        );

        let fps_only = validate_screenshare_config(
            &ScreenshareConfig {
                fps: FrameRatePreset::Fps60,
                ..base_cfg.clone()
            },
            &caps,
        )
        .unwrap();
        assert_eq!(
            classify_screenshare_update(&base, &fps_only),
            ScreenshareUpdateKind::LiveResolutionOrFpsOnly
        );

        let res_and_fps = validate_screenshare_config(
            &ScreenshareConfig {
                resolution: ResolutionPreset::Native,
                fps: FrameRatePreset::Fps15,
                ..base_cfg.clone()
            },
            &caps,
        )
        .unwrap();
        assert_eq!(
            classify_screenshare_update(&base, &res_and_fps),
            ScreenshareUpdateKind::LiveResolutionOrFpsOnly
        );

        // Bitrate, codec, encoder backend, capture source, audio source, and system-audio
        // changes MUST require restart/republish.
        let restart_cases = [
            (
                "bitrate",
                ScreenshareConfig {
                    max_bitrate_bps: 6_500_000,
                    ..base_cfg.clone()
                },
            ),
            (
                "codec",
                ScreenshareConfig {
                    codec: VideoCodec::Vp9,
                    preferred_backend: Some(EncoderBackend::Vaapi),
                    ..base_cfg.clone()
                },
            ),
            (
                "backend",
                ScreenshareConfig {
                    preferred_backend: Some(EncoderBackend::Software),
                    ..base_cfg.clone()
                },
            ),
            (
                "capture_source",
                ScreenshareConfig {
                    capture_source_id: Some("monitor-2".to_owned()),
                    ..base_cfg.clone()
                },
            ),
            (
                "audio_source",
                ScreenshareConfig {
                    audio_source_id: Some("app:spotify".to_owned()),
                    ..base_cfg.clone()
                },
            ),
            (
                "include_system_audio",
                ScreenshareConfig {
                    include_system_audio: false,
                    ..base_cfg
                },
            ),
        ];
        for (label, cfg) in restart_cases {
            let next = validate_screenshare_config(&cfg, &caps).expect(label);
            assert_eq!(
                classify_screenshare_update(&base, &next),
                ScreenshareUpdateKind::RequiresRestart,
                "{label} change must require screenshare restart/republish"
            );
        }
    }

    #[test]
    fn classify_screenshare_update_dual_share_live_layout_vs_restart() {
        use ratrix_media::{
            DualShareConfig, DualShareFocusMode, DualShareLayout, PipCorner, PipScale,
        };

        let caps = sample_caps();
        let base_dual_cfg = ScreenshareConfig {
            codec: VideoCodec::H264,
            resolution: ResolutionPreset::P1080,
            fps: FrameRatePreset::Fps60,
            max_bitrate_bps: 6_500_000,
            preferred_backend: Some(EncoderBackend::Nvenc),
            include_system_audio: true,
            dual_share: DualShareConfig {
                enabled: true,
                layout: DualShareLayout::SideBySide,
                focus_mode: DualShareFocusMode::Composite,
                swapped: false,
                slot_a_target_id: Some("window:1:Firefox".to_owned()),
                slot_b_target_id: Some("window:2:VSCode".to_owned()),
                slot_a_label: Some("Firefox".to_owned()),
                slot_b_label: Some("VSCode".to_owned()),
                ..Default::default()
            },
            ..Default::default()
        };
        let base_dual = validate_screenshare_config(&base_dual_cfg, &caps).unwrap();

        // Layout, swap, and solo changes classify strictly as LiveDualLayoutOnly (zero restart).
        for (name, mut next_dual) in [
            ("top_bottom", base_dual_cfg.dual_share.clone()),
            ("focus_side", base_dual_cfg.dual_share.clone()),
            ("pip_tl", base_dual_cfg.dual_share.clone()),
            ("swap", base_dual_cfg.dual_share.clone()),
            ("solo_a", base_dual_cfg.dual_share.clone()),
            ("solo_b", base_dual_cfg.dual_share.clone()),
        ] {
            match name {
                "top_bottom" => next_dual.layout = DualShareLayout::TopBottom,
                "focus_side" => next_dual.layout = DualShareLayout::FocusSide,
                "pip_tl" => {
                    next_dual.layout = DualShareLayout::PictureInPicture {
                        corner: PipCorner::TopLeft,
                        scale: PipScale::Medium,
                    }
                }
                "swap" => next_dual.swapped = true,
                "solo_a" => next_dual.focus_mode = DualShareFocusMode::SoloA,
                "solo_b" => next_dual.focus_mode = DualShareFocusMode::SoloB,
                _ => unreachable!(),
            }
            let next = validate_screenshare_config(
                &ScreenshareConfig {
                    dual_share: next_dual,
                    ..base_dual_cfg.clone()
                },
                &caps,
            )
            .unwrap();
            assert_eq!(
                classify_screenshare_update(&base_dual, &next),
                ScreenshareUpdateKind::LiveDualLayoutOnly,
                "{name} must classify as LiveDualLayoutOnly"
            );
        }

        // Toggling Single <-> Dual requires restart.
        let single = validate_screenshare_config(
            &ScreenshareConfig {
                dual_share: DualShareConfig {
                    enabled: false,
                    ..base_dual_cfg.dual_share.clone()
                },
                ..base_dual_cfg.clone()
            },
            &caps,
        )
        .unwrap();
        assert_eq!(
            classify_screenshare_update(&base_dual, &single),
            ScreenshareUpdateKind::RequiresRestart
        );
    }

    #[test]
    fn pixel_budget_scaling_preserves_tight_packed_dual_canvases_without_squashing() {
        let p1080_budget = ResolutionPreset::P1080.pixel_budget();
        assert_eq!(p1080_budget, Some(1920 * 1080));

        // Tight-packed 1080p Dual-App canvases (SideBySide 2560x720, FocusSide 2304x896,
        // TopBottom 1280x1440) all fit within 1080p's 2.07M pixel budget -> preserved 1:1!
        assert_eq!(
            ResolutionPreset::compute_output_dimensions_for_pixel_budget(2560, 720, p1080_budget),
            (2560, 720)
        );
        assert_eq!(
            ResolutionPreset::compute_output_dimensions_for_pixel_budget(2304, 896, p1080_budget),
            (2304, 896)
        );
        assert_eq!(
            ResolutionPreset::compute_output_dimensions_for_pixel_budget(1280, 1440, p1080_budget),
            (1280, 1440)
        );

        // Oversized input (e.g. 2560x720 on 720p preset budget) scales down cleanly inside budget.
        let p720_budget = ResolutionPreset::P720.pixel_budget();
        let (w720, h720) =
            ResolutionPreset::compute_output_dimensions_for_pixel_budget(2560, 720, p720_budget);
        assert_eq!(w720 % 2, 0);
        assert_eq!(h720 % 2, 0);
        assert!(u64::from(w720) * u64::from(h720) <= p720_budget.unwrap());

        // Single-app direct bounds path remains 100% untouched.
        assert_eq!(
            ResolutionPreset::P1080.compute_output_dimensions(2560, 720),
            (1920, 540)
        );
    }
}
