#![forbid(unsafe_code)]

//! Hardware GPU classification, conditional dual-GPU prompt logic, and encoder filtering.
//!
//! Implements the pure-Rust rules for `SPEC.md` §4.3 so UI Settings and first-launch modals can
//! make deterministic decisions without probing physical hardware in tests.

use serde::{Deserialize, Serialize};

/// Broad GPU architecture classification used for UI renderer selection and encoder hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GpuClass {
    /// Integrated GPU (shared system memory, low power; preserves dGPU VRAM/clocks for games).
    Integrated,
    /// Discrete GPU (dedicated VRAM; extra headroom for high-refresh multi-monitor compositing).
    Discrete,
    /// Virtual, software, or unclassified graphics adapter.
    Other,
}

/// Known PCI GPU vendor identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GpuVendor {
    Intel,
    Amd,
    Nvidia,
    Other(u32),
}

impl GpuVendor {
    #[inline]
    pub const fn from_pci_vendor_id(vendor_id: u32) -> Self {
        match vendor_id {
            0x8086 => Self::Intel,
            0x1002 => Self::Amd,
            0x10de => Self::Nvidia,
            other => Self::Other(other),
        }
    }

    #[inline]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Intel => "Intel",
            Self::Amd => "AMD",
            Self::Nvidia => "NVIDIA",
            Self::Other(_) => "Other",
        }
    }
}

/// Detected host graphics adapter metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GpuInfo {
    pub id: String,
    pub name: String,
    pub vendor: GpuVendor,
    pub vendor_id: u32,
    pub device_id: u32,
    pub class: GpuClass,
    pub dedicated_vram_mb: Option<u64>,
    pub driver_name: Option<String>,
    pub render_node: Option<String>,
}

/// Screenshare video codecs selectable in Ratrix (`SPEC.md` §4.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum VideoCodec {
    H264,
    Vp8,
    Vp9,
    Av1,
}

impl VideoCodec {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::H264 => "H.264",
            Self::Vp8 => "VP8",
            Self::Vp9 => "VP9",
            Self::Av1 => "AV1",
        }
    }
}

/// Supported screenshare encoder backends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EncoderBackend {
    Nvenc,
    Vaapi,
    MediaFoundation,
    Software,
}

impl EncoderBackend {
    #[inline]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Nvenc => "NVIDIA NVENC (Hardware)",
            Self::Vaapi => "VA-API Hardware (Intel / AMD)",
            Self::MediaFoundation => "Windows Media Foundation (Hardware)",
            Self::Software => "CPU Software Fallback (OpenH264 / libvpx / SVT)",
        }
    }

    /// Lower number = preferred earlier in automatic hardware fallback selection.
    #[inline]
    pub const fn priority_rank(self) -> u8 {
        match self {
            Self::Nvenc => 0,
            Self::Vaapi => 1,
            Self::MediaFoundation => 2,
            Self::Software => 3,
        }
    }

    #[inline]
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }
}

/// Locally probed video encoder capability entry presented in `Settings → Graphics & Encoding`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderCapability {
    pub backend: EncoderBackend,
    pub display_name: String,
    pub gpu_id: Option<String>,
    pub gpu_class: Option<GpuClass>,
    pub supported_codecs: Vec<VideoCodec>,
    pub vram_fps_tradeoff: String,
    pub is_hardware: bool,
    pub available: bool,
}

/// Direction of a local host audio endpoint (microphone input or speaker/headset output).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AudioDeviceDirection {
    Input,
    Output,
}

/// Probed host microphone input or speaker/headset output device.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub name: String,
    pub direction: AudioDeviceDirection,
    #[serde(default)]
    pub is_default: bool,
    /// Stable backend node identifier when available (e.g., PipeWire `node.name`).
    #[serde(default)]
    pub node_name: Option<String>,
    /// `true` for virtual/DSP/null audio endpoints (EasyEffects, NoiseTorch, Broadcast, etc.).
    #[serde(default)]
    pub is_virtual: bool,
}

/// Result of resolving a preferred audio device against enumerated host endpoints.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedAudioDevice {
    pub name: String,
    pub fell_back: bool,
}

/// Returns `true` for monitor capture pseudo-sources (`.monitor` suffix or `"Monitor of ..."`).
pub fn is_monitor_audio_device(name: &str, node_name: Option<&str>) -> bool {
    let name_low = name.trim().to_ascii_lowercase();
    let node_low = node_name
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();
    name_low.ends_with(".monitor")
        || name_low.starts_with("monitor of ")
        || node_low.ends_with(".monitor")
        || node_low.starts_with("monitor of ")
}

/// Returns `true` for dummy/null audio sinks (`"null"`, `"auto_null"`, `"Dummy Output"`, etc.).
pub fn is_dummy_or_null_sink(name: &str, node_name: Option<&str>) -> bool {
    let matches_dummy = |raw: &str| {
        let low = raw.trim().to_ascii_lowercase();
        low == "null"
            || low == "auto_null"
            || low.starts_with("auto_null.")
            || low == "dummy output"
            || low.contains("dummy output")
            || low.contains("discard all samples")
            || low.contains("generate zero samples")
    };
    matches_dummy(name) || node_name.is_some_and(matches_dummy)
}

/// Returns `true` when an audio endpoint looks like a virtual, DSP, or null/dummy device
/// (EasyEffects, NoiseTorch, DeepFilterNet, RNNoise, Krisp, Voicemeeter, VB-Cable, Sonar,
/// Broadcast, virtual/null/auto_null/dummy).
pub fn is_virtual_audio_device_hint(name: &str, node_name: Option<&str>) -> bool {
    const TOKENS: &[&str] = &[
        "easyeffects_",
        "easy effects",
        "noisetorch",
        "deepfilternet",
        "rnnoise",
        "krisp",
        "voicemeeter",
        "vb-cable",
        "vbcable",
        "sonar",
        "broadcast",
        "virtual",
        "auto_null",
        "dummy",
    ];
    let matches = |raw: &str| {
        let low = raw.trim().to_ascii_lowercase();
        low == "null" || TOKENS.iter().any(|tok| low.contains(tok))
    };
    matches(name)
        || node_name.is_some_and(matches)
        || is_dummy_or_null_sink(name, node_name)
        || is_monitor_audio_device(name, node_name)
}

/// Returns `true` when a microphone endpoint likely already performs noise suppression
/// (EasyEffects source, NoiseTorch, DeepFilterNet, RNNoise, NVIDIA Broadcast, Krisp).
pub fn is_denoised_virtual_mic(name: &str, node_name: Option<&str>) -> bool {
    const TOKENS: &[&str] = &[
        "easyeffects_source",
        "easy effects source",
        "noisetorch",
        "deepfilternet",
        "rnnoise",
        "nvidia broadcast",
        "krisp",
    ];
    let matches = |raw: &str| {
        let low = raw.trim().to_ascii_lowercase();
        TOKENS.iter().any(|tok| low.contains(tok))
    };
    matches(name) || node_name.is_some_and(matches)
}

/// Returns `true` for blank, virtual pseudo-plugin, monitor, dummy/null, or noisy ALSA
/// device names that should not be selected as automatic fallback endpoints.
pub fn is_virtual_or_pseudo_audio_device(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    lower.is_empty()
        || is_monitor_audio_device(&lower, None)
        || is_dummy_or_null_sink(&lower, None)
        || lower == "default"
        || lower == "sysdefault"
        || lower == "system default"
        || lower == "oss"
        || lower == "lavrate"
        || lower == "samplerate"
        || lower == "speex"
        || lower.starts_with("speex:")
        || lower.starts_with("speex ")
        || lower == "speexrate"
        || lower.contains("speex resampler")
        || lower.contains("speex dsp")
        || lower == "upmix"
        || lower == "vdownmix"
        || lower == "jack"
        || lower.starts_with("surround")
        || lower.starts_with("front:")
        || lower.starts_with("rear:")
        || lower.starts_with("center_lfe:")
        || lower.starts_with("side:")
        || lower.starts_with("iec958")
        || lower.starts_with("spdif")
        || lower.starts_with("dmix:")
        || lower.starts_with("dsnoop:")
        || lower.starts_with("hw:")
        || lower.starts_with("plughw:")
}

/// Resolves `preferred_name` against `devices` (exact match -> case-insensitive substring match ->
/// system default / first valid non-virtual device).
pub fn resolve_preferred_or_fallback_device(
    devices: &[AudioDeviceInfo],
    preferred_name: Option<&str>,
) -> Option<ResolvedAudioDevice> {
    let valid: Vec<(&str, bool)> = devices
        .iter()
        .filter_map(|dev| {
            let trimmed = dev.name.trim();
            if is_virtual_or_pseudo_audio_device(trimmed) {
                None
            } else {
                Some((trimmed, dev.is_default))
            }
        })
        .collect();
    if valid.is_empty() {
        return None;
    }

    let target = preferred_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("System Default"));

    let default_or_first = || -> ResolvedAudioDevice {
        let chosen = valid
            .iter()
            .find(|(_, is_default)| *is_default)
            .or_else(|| valid.first())
            .map(|(name, _)| (*name).to_owned())
            .unwrap_or_default();
        ResolvedAudioDevice {
            name: chosen,
            fell_back: false,
        }
    };

    let Some(target) = target else {
        return Some(default_or_first());
    };

    if let Some((exact, _)) = valid
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(target))
    {
        return Some(ResolvedAudioDevice {
            name: (*exact).to_owned(),
            fell_back: false,
        });
    }

    let target_lower = target.to_ascii_lowercase();
    if let Some((partial, _)) = valid.iter().find(|(name, _)| {
        let name_lower = name.to_ascii_lowercase();
        name_lower.contains(&target_lower) || target_lower.contains(&name_lower)
    }) {
        return Some(ResolvedAudioDevice {
            name: (*partial).to_owned(),
            fell_back: false,
        });
    }

    let mut fallback = default_or_first();
    fallback.fell_back = true;
    Some(fallback)
}

/// Deduplicates, trims, and filters host audio device names while preserving default priority.
pub fn normalize_audio_devices(devices: Vec<AudioDeviceInfo>) -> Vec<AudioDeviceInfo> {
    let mut out: Vec<AudioDeviceInfo> = Vec::with_capacity(devices.len());
    for mut dev in devices {
        let trimmed = dev.name.trim();
        if trimmed.is_empty()
            || trimmed.eq_ignore_ascii_case("null")
            || trimmed.eq_ignore_ascii_case("default")
            || trimmed.eq_ignore_ascii_case("sysdefault")
            || trimmed.eq_ignore_ascii_case("system default")
        {
            continue;
        }
        dev.name = trimmed.to_owned();
        dev.node_name = dev
            .node_name
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        dev.is_virtual |= is_virtual_audio_device_hint(&dev.name, dev.node_name.as_deref());
        if let Some(existing) = out.iter_mut().find(|e| {
            e.direction == dev.direction
                && (e
                    .node_name
                    .as_deref()
                    .zip(dev.node_name.as_deref())
                    .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
                    || e.name.eq_ignore_ascii_case(&dev.name))
        }) {
            existing.is_default |= dev.is_default;
            existing.is_virtual |= dev.is_virtual;
            if existing.node_name.is_none() {
                existing.node_name = dev.node_name;
            }
        } else {
            out.push(dev);
        }
    }
    out.sort_by(|a, b| {
        b.is_default.cmp(&a.is_default).then_with(|| {
            a.name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase())
        })
    });
    out
}

/// Aggregated GPU, encoder, and audio endpoint capabilities detected by [`crate::traits::HardwareProbe`].
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HardwareCapabilities {
    pub gpus: Vec<GpuInfo>,
    pub encoders: Vec<EncoderCapability>,
    #[serde(default)]
    pub audio_inputs: Vec<AudioDeviceInfo>,
    #[serde(default)]
    pub audio_outputs: Vec<AudioDeviceInfo>,
}

impl HardwareCapabilities {
    #[inline]
    pub fn has_integrated_gpu(&self) -> bool {
        self.gpus.iter().any(|g| g.class == GpuClass::Integrated)
    }

    #[inline]
    pub fn has_discrete_gpu(&self) -> bool {
        self.gpus.iter().any(|g| g.class == GpuClass::Discrete)
    }

    /// Conditional first-launch GPU modal trigger (`SPEC.md` §4.3):
    /// returns `true` ONLY when BOTH at least one `Integrated` AND at least one `Discrete` GPU exist.
    #[inline]
    pub fn should_prompt_gpu_selection(&self) -> bool {
        self.has_integrated_gpu() && self.has_discrete_gpu()
    }

    /// Recommends the iGPU when both iGPU and dGPU exist so gaming VRAM/clocks stay untouched.
    pub fn recommended_ui_gpu(&self) -> Option<&GpuInfo> {
        self.gpus
            .iter()
            .find(|g| g.class == GpuClass::Integrated)
            .or_else(|| self.gpus.iter().find(|g| g.class == GpuClass::Discrete))
            .or_else(|| self.gpus.first())
    }

    /// Returns ONLY locally available encoders with at least one supported codec, sorted by
    /// hardware priority (`Nvenc` / `Vaapi` / `MediaFoundation` before `Software`).
    pub fn available_encoders(&self) -> Vec<&EncoderCapability> {
        let mut out: Vec<&EncoderCapability> = self
            .encoders
            .iter()
            .filter(|e| e.available && !e.supported_codecs.is_empty())
            .collect();
        out.sort_by_key(|e| {
            (
                if e.is_hardware { 0u8 } else { 1u8 },
                e.backend.priority_rank(),
            )
        });
        out
    }

    /// Filters [`Self::available_encoders`] to backends capable of encoding `codec`.
    pub fn available_encoders_for_codec(&self, codec: VideoCodec) -> Vec<&EncoderCapability> {
        self.available_encoders()
            .into_iter()
            .filter(|e| e.supported_codecs.contains(&codec))
            .collect()
    }

    /// Returns `true` when at least one available *hardware* encoder supports `codec`.
    #[inline]
    pub fn has_hardware_codec(&self, codec: VideoCodec) -> bool {
        self.encoders
            .iter()
            .any(|e| e.available && e.is_hardware && e.supported_codecs.contains(&codec))
    }

    /// Returns whether `codec` is selectable for screensharing on this host.
    ///
    /// `AV1` is strictly gated on verified hardware AV1 support so GPUs without HW AV1
    /// (e.g. Turing GTX 1650 SUPER) do not expose broken or prohibitively heavy AV1 options.
    #[inline]
    pub fn is_codec_selectable(&self, codec: VideoCodec) -> bool {
        match codec {
            VideoCodec::Av1 => self.has_hardware_codec(VideoCodec::Av1),
            VideoCodec::H264 | VideoCodec::Vp8 | VideoCodec::Vp9 => {
                !self.available_encoders_for_codec(codec).is_empty()
            }
        }
    }

    /// Returns ordered selectable screenshare codecs supported by the probed host & runtime.
    pub fn selectable_screenshare_codecs(&self) -> Vec<VideoCodec> {
        [
            VideoCodec::H264,
            VideoCodec::Vp8,
            VideoCodec::Vp9,
            VideoCodec::Av1,
        ]
        .into_iter()
        .filter(|&codec| self.is_codec_selectable(codec))
        .collect()
    }

    /// Selects the active encoder for `codec`:
    /// 1. User's `preferred` backend if available and supports `codec`
    /// 2. Highest-priority available hardware encoder supporting `codec`
    /// 3. Available `Software` encoder supporting `codec`
    /// 4. Built-in [`software_fallback_encoder()`]
    pub fn select_encoder(
        &self,
        preferred: Option<EncoderBackend>,
        codec: VideoCodec,
    ) -> EncoderCapability {
        let candidates = self.available_encoders_for_codec(codec);
        if let Some(pref) = preferred {
            if let Some(found) = candidates.iter().find(|e| e.backend == pref) {
                return (*found).clone();
            }
        }
        if let Some(best) = candidates.into_iter().next() {
            return best.clone();
        }
        software_fallback_encoder()
    }
}

/// Inline Settings UI explanation for choosing a UI renderer GPU class.
#[inline]
pub const fn ui_gpu_tradeoff_description(class: GpuClass) -> &'static str {
    match class {
        GpuClass::Integrated => {
            "Recommended for gaming — keeps dedicated GPU VRAM and clocks completely untouched."
        }
        GpuClass::Discrete => {
            "Extra headroom for multi-monitor high-refresh setups; reserves small dGPU VRAM and keeps clocks active."
        }
        GpuClass::Other => {
            "Fallback or virtual display adapter; lower performance for high-refresh rendering."
        }
    }
}

/// Inline Settings UI explanation of VRAM/FPS vs. codec quality trade-offs per encoder backend.
#[inline]
pub const fn encoder_tradeoff_description(
    backend: EncoderBackend,
    gpu_class: Option<GpuClass>,
) -> &'static str {
    match (backend, gpu_class) {
        (EncoderBackend::Nvenc, _) => {
            "Dedicated NVENC silicon: minimal CPU load and steady 60 FPS, using a small slice of dGPU VRAM and video engine power."
        }
        (EncoderBackend::Vaapi, Some(GpuClass::Integrated)) => {
            "iGPU VA-API hardware encode: offloads capture encoding from CPU and keeps discrete gaming GPU VRAM untouched."
        }
        (EncoderBackend::Vaapi, _) => {
            "VA-API hardware encode: low CPU usage and smooth 60 FPS with modest GPU memory footprint."
        }
        (EncoderBackend::MediaFoundation, _) => {
            "Windows Media Foundation hardware MFT: low CPU overhead and steady FPS using host GPU encode hardware."
        }
        (EncoderBackend::Software, _) => {
            "CPU software encode: zero GPU VRAM impact and high quality per bit at lower FPS, but increases CPU usage during 1080p/1440p 60 FPS shares."
        }
    }
}

/// Deduplicates and formats a GPU adapter name with its vendor label.
///
/// Only prepends the vendor name when the adapter string does not already start
/// with it (case-insensitively), and collapses repeated leading vendor tokens
/// such as `"NVIDIA NVIDIA GeForce GTX 1650 SUPER"` into `"NVIDIA GeForce GTX 1650 SUPER"`.
pub fn format_gpu_display_name(vendor: GpuVendor, adapter_name: &str) -> String {
    let trimmed = adapter_name.trim();
    if trimmed.is_empty() {
        return match vendor {
            GpuVendor::Other(_) => "Unknown GPU".to_owned(),
            _ => format!("{} GPU", vendor.name()),
        };
    }

    let vendor_label = match vendor {
        GpuVendor::Other(_) => return trimmed.to_owned(),
        _ => vendor.name(),
    };

    let mut rest = trimmed;
    let mut saw_vendor = false;
    while let Some(after) = strip_leading_vendor_word(rest, vendor_label) {
        saw_vendor = true;
        let next = after.trim_start();
        if next.is_empty() {
            return vendor_label.to_owned();
        }
        rest = next;
    }

    if saw_vendor {
        format!("{vendor_label} {rest}")
    } else if starts_with_vendor_prefix_ci(trimmed, vendor_label) {
        trimmed.to_owned()
    } else {
        format!("{vendor_label} {trimmed}")
    }
}

/// Formats an NVENC encoder display name without repeating `"NVIDIA "` inside the parentheses.
pub fn format_nvenc_display_name(gpu_name: &str) -> String {
    let normalized = format_gpu_display_name(GpuVendor::Nvidia, gpu_name);
    let inner = strip_leading_vendor_word(&normalized, "NVIDIA")
        .map(str::trim_start)
        .filter(|s| !s.is_empty())
        .unwrap_or(normalized.as_str());
    format!("NVIDIA NVENC ({inner})")
}

fn starts_with_vendor_prefix_ci(text: &str, vendor: &str) -> bool {
    if text.len() < vendor.len() || !text.is_char_boundary(vendor.len()) {
        return false;
    }
    let (head, tail) = text.split_at(vendor.len());
    if !head.eq_ignore_ascii_case(vendor) {
        return false;
    }
    tail.chars()
        .next()
        .is_none_or(|c| !c.is_ascii_alphanumeric())
}

fn strip_leading_vendor_word<'a>(text: &'a str, vendor: &str) -> Option<&'a str> {
    if text.len() < vendor.len() || !text.is_char_boundary(vendor.len()) {
        return None;
    }
    let (head, tail) = text.split_at(vendor.len());
    if !head.eq_ignore_ascii_case(vendor) {
        return None;
    }
    match tail.chars().next() {
        None => Some(tail),
        Some(c) if c.is_whitespace() => Some(tail),
        _ => None,
    }
}

/// Canonical CPU software fallback capability guaranteed on all Linux and Windows hosts.
pub fn software_fallback_encoder() -> EncoderCapability {
    EncoderCapability {
        backend: EncoderBackend::Software,
        display_name: EncoderBackend::Software.display_label().to_owned(),
        gpu_id: None,
        gpu_class: None,
        supported_codecs: vec![VideoCodec::H264, VideoCodec::Vp8, VideoCodec::Vp9],
        vram_fps_tradeoff: encoder_tradeoff_description(EncoderBackend::Software, None).to_owned(),
        is_hardware: false,
        available: true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gpu(id: &str, class: GpuClass, vendor: GpuVendor) -> GpuInfo {
        GpuInfo {
            id: id.to_owned(),
            name: format!("{id} GPU"),
            vendor,
            vendor_id: match vendor {
                GpuVendor::Intel => 0x8086,
                GpuVendor::Amd => 0x1002,
                GpuVendor::Nvidia => 0x10de,
                GpuVendor::Other(v) => v,
            },
            device_id: 1,
            class,
            dedicated_vram_mb: Some(if class == GpuClass::Discrete { 4096 } else { 0 }),
            driver_name: None,
            render_node: None,
        }
    }

    #[test]
    fn dual_gpu_prompt_matrix() {
        let empty = HardwareCapabilities::default();
        assert!(!empty.should_prompt_gpu_selection());
        assert!(empty.recommended_ui_gpu().is_none());

        let igpu_only = HardwareCapabilities {
            gpus: vec![gpu("igpu", GpuClass::Integrated, GpuVendor::Intel)],
            ..Default::default()
        };
        assert!(!igpu_only.should_prompt_gpu_selection());
        assert_eq!(igpu_only.recommended_ui_gpu().unwrap().id, "igpu");

        let dgpu_only = HardwareCapabilities {
            gpus: vec![gpu("dgpu", GpuClass::Discrete, GpuVendor::Nvidia)],
            ..Default::default()
        };
        assert!(!dgpu_only.should_prompt_gpu_selection());
        assert_eq!(dgpu_only.recommended_ui_gpu().unwrap().id, "dgpu");

        let two_dgpus = HardwareCapabilities {
            gpus: vec![
                gpu("dgpu0", GpuClass::Discrete, GpuVendor::Nvidia),
                gpu("dgpu1", GpuClass::Discrete, GpuVendor::Amd),
            ],
            ..Default::default()
        };
        assert!(!two_dgpus.should_prompt_gpu_selection());

        let other_plus_dgpu = HardwareCapabilities {
            gpus: vec![
                gpu("llvmpipe", GpuClass::Other, GpuVendor::Other(0)),
                gpu("dgpu", GpuClass::Discrete, GpuVendor::Nvidia),
            ],
            ..Default::default()
        };
        assert!(!other_plus_dgpu.should_prompt_gpu_selection());

        let other_plus_igpu = HardwareCapabilities {
            gpus: vec![
                gpu("llvmpipe", GpuClass::Other, GpuVendor::Other(0)),
                gpu("igpu", GpuClass::Integrated, GpuVendor::Amd),
            ],
            ..Default::default()
        };
        assert!(!other_plus_igpu.should_prompt_gpu_selection());

        let dual_igpu_dgpu = HardwareCapabilities {
            gpus: vec![
                gpu("dgpu", GpuClass::Discrete, GpuVendor::Nvidia),
                gpu("igpu", GpuClass::Integrated, GpuVendor::Intel),
            ],
            ..Default::default()
        };
        assert!(dual_igpu_dgpu.should_prompt_gpu_selection());
        assert_eq!(dual_igpu_dgpu.recommended_ui_gpu().unwrap().id, "igpu");

        let dual_plus_other = HardwareCapabilities {
            gpus: vec![
                gpu("llvmpipe", GpuClass::Other, GpuVendor::Other(0)),
                gpu("dgpu", GpuClass::Discrete, GpuVendor::Nvidia),
                gpu("igpu", GpuClass::Integrated, GpuVendor::Amd),
            ],
            ..Default::default()
        };
        assert!(dual_plus_other.should_prompt_gpu_selection());
    }

    #[test]
    fn encoder_filtering_and_fallback_ordering() {
        let caps = HardwareCapabilities {
            gpus: vec![
                gpu("igpu", GpuClass::Integrated, GpuVendor::Intel),
                gpu("dgpu", GpuClass::Discrete, GpuVendor::Nvidia),
            ],
            encoders: vec![
                software_fallback_encoder(),
                EncoderCapability {
                    backend: EncoderBackend::Vaapi,
                    display_name: "Disabled VAAPI".to_owned(),
                    gpu_id: Some("igpu".to_owned()),
                    gpu_class: Some(GpuClass::Integrated),
                    supported_codecs: vec![VideoCodec::H264, VideoCodec::Vp9],
                    vram_fps_tradeoff: encoder_tradeoff_description(
                        EncoderBackend::Vaapi,
                        Some(GpuClass::Integrated),
                    )
                    .to_owned(),
                    is_hardware: true,
                    available: false,
                },
                EncoderCapability {
                    backend: EncoderBackend::Vaapi,
                    display_name: "Empty VAAPI".to_owned(),
                    gpu_id: Some("igpu".to_owned()),
                    gpu_class: Some(GpuClass::Integrated),
                    supported_codecs: vec![],
                    vram_fps_tradeoff: "n/a".to_owned(),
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
                EncoderCapability {
                    backend: EncoderBackend::Nvenc,
                    display_name: EncoderBackend::Nvenc.display_label().to_owned(),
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
            ],
            ..Default::default()
        };

        let avail = caps.available_encoders();
        assert_eq!(avail.len(), 3);
        assert_eq!(avail[0].backend, EncoderBackend::Nvenc);
        assert_eq!(avail[1].backend, EncoderBackend::Vaapi);
        assert_eq!(avail[2].backend, EncoderBackend::Software);

        // Preferred VA-API works for VP9.
        assert_eq!(
            caps.select_encoder(Some(EncoderBackend::Vaapi), VideoCodec::Vp9)
                .backend,
            EncoderBackend::Vaapi
        );
        // Preferred NVENC lacks VP9, so falls back to available VA-API HW before Software.
        assert_eq!(
            caps.select_encoder(Some(EncoderBackend::Nvenc), VideoCodec::Vp9)
                .backend,
            EncoderBackend::Vaapi
        );
        // No HW encoder advertises AV1 and software fallback excludes AV1 -> strictly gated out.
        assert!(!caps.has_hardware_codec(VideoCodec::Av1));
        assert!(!caps.is_codec_selectable(VideoCodec::Av1));
        assert!(caps
            .available_encoders_for_codec(VideoCodec::Av1)
            .is_empty());

        // Software fallback still serves VP8 when NVENC/VAAPI only expose H.264/VP9.
        assert_eq!(
            caps.select_encoder(Some(EncoderBackend::Nvenc), VideoCodec::Vp8)
                .backend,
            EncoderBackend::Software
        );
    }

    #[test]
    fn turing_gtx_1650_super_excludes_av1_and_av1_hw_enables_it() {
        let gtx_1650_super = HardwareCapabilities {
            gpus: vec![gpu("dgpu", GpuClass::Discrete, GpuVendor::Nvidia)],
            encoders: vec![
                EncoderCapability {
                    backend: EncoderBackend::Nvenc,
                    display_name: format_nvenc_display_name("NVIDIA GeForce GTX 1650 SUPER"),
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

        assert!(!gtx_1650_super.has_hardware_codec(VideoCodec::Av1));
        assert!(!gtx_1650_super.is_codec_selectable(VideoCodec::Av1));
        assert_eq!(
            gtx_1650_super.selectable_screenshare_codecs(),
            vec![VideoCodec::H264, VideoCodec::Vp8, VideoCodec::Vp9]
        );

        let rtx_4070_av1 = HardwareCapabilities {
            gpus: vec![gpu("dgpu", GpuClass::Discrete, GpuVendor::Nvidia)],
            encoders: vec![
                EncoderCapability {
                    backend: EncoderBackend::Nvenc,
                    display_name: format_nvenc_display_name("NVIDIA GeForce RTX 4070"),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(GpuClass::Discrete),
                    supported_codecs: vec![VideoCodec::H264, VideoCodec::Av1],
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

        assert!(rtx_4070_av1.has_hardware_codec(VideoCodec::Av1));
        assert!(rtx_4070_av1.is_codec_selectable(VideoCodec::Av1));
        assert_eq!(
            rtx_4070_av1.selectable_screenshare_codecs(),
            vec![
                VideoCodec::H264,
                VideoCodec::Vp8,
                VideoCodec::Vp9,
                VideoCodec::Av1,
            ]
        );
    }

    #[test]
    fn descriptions_and_labels_are_non_empty() {
        for class in [GpuClass::Integrated, GpuClass::Discrete, GpuClass::Other] {
            assert!(!ui_gpu_tradeoff_description(class).is_empty());
        }
        for backend in [
            EncoderBackend::Nvenc,
            EncoderBackend::Vaapi,
            EncoderBackend::MediaFoundation,
            EncoderBackend::Software,
        ] {
            assert!(!backend.display_label().is_empty());
            assert!(!encoder_tradeoff_description(backend, Some(GpuClass::Integrated)).is_empty());
        }
    }

    #[test]
    fn gpu_display_name_deduplicates_vendor_prefixes() {
        assert_eq!(
            format_gpu_display_name(GpuVendor::Nvidia, "NVIDIA GeForce GTX 1650 SUPER"),
            "NVIDIA GeForce GTX 1650 SUPER"
        );
        assert_eq!(
            format_gpu_display_name(GpuVendor::Nvidia, "nvidia GeForce GTX 1650 SUPER"),
            "NVIDIA GeForce GTX 1650 SUPER"
        );
        assert_eq!(
            format_gpu_display_name(GpuVendor::Nvidia, "NVIDIA NVIDIA GeForce GTX 1650 SUPER"),
            "NVIDIA GeForce GTX 1650 SUPER"
        );
        assert_eq!(
            format_gpu_display_name(GpuVendor::Nvidia, "GeForce GTX 1650 SUPER"),
            "NVIDIA GeForce GTX 1650 SUPER"
        );
        assert_eq!(
            format_gpu_display_name(GpuVendor::Intel, "Intel(R) UHD Graphics 630"),
            "Intel(R) UHD Graphics 630"
        );
        assert_eq!(
            format_gpu_display_name(GpuVendor::Amd, "Radeon RX 6800 XT"),
            "AMD Radeon RX 6800 XT"
        );
        assert_eq!(
            format_gpu_display_name(GpuVendor::Other(0), "llvmpipe (LLVM 17.0.6)"),
            "llvmpipe (LLVM 17.0.6)"
        );
        assert_eq!(
            format_nvenc_display_name("NVIDIA NVIDIA GeForce GTX 1650 SUPER"),
            "NVIDIA NVENC (GeForce GTX 1650 SUPER)"
        );
        assert_eq!(
            format_nvenc_display_name("GeForce RTX 4070"),
            "NVIDIA NVENC (GeForce RTX 4070)"
        );
    }

    #[test]
    fn normalize_audio_devices_deduplicates_filters_blanks_and_orders_default_first() {
        let mk = |name: &str, is_default: bool| AudioDeviceInfo {
            name: name.to_owned(),
            direction: AudioDeviceDirection::Input,
            is_default,
            node_name: None,
            is_virtual: false,
        };
        let normalized = normalize_audio_devices(vec![
            mk("   ", false),
            mk("null", false),
            mk("USB Condenser Mic", false),
            AudioDeviceInfo {
                name: "usb condenser mic ".to_owned(),
                direction: AudioDeviceDirection::Input,
                is_default: true,
                node_name: Some("alsa_input.usb-mic".to_owned()),
                is_virtual: false,
            },
            mk("Analog Mic", false),
        ]);
        assert_eq!(normalized.len(), 2);
        assert_eq!(normalized[0].name, "USB Condenser Mic");
        assert!(normalized[0].is_default);
        assert_eq!(
            normalized[0].node_name.as_deref(),
            Some("alsa_input.usb-mic")
        );
        assert!(!normalized[0].is_virtual);
        assert_eq!(normalized[1].name, "Analog Mic");
        assert!(!normalized[1].is_default);
    }

    #[test]
    fn audio_device_metadata_classifies_virtual_monitor_dummy_and_denoised_mics() {
        assert!(is_monitor_audio_device("Monitor of Built-in Audio", None));
        assert!(is_monitor_audio_device(
            "Headset",
            Some("alsa_output.usb.monitor")
        ));
        assert!(!is_monitor_audio_device(
            "USB Mic",
            Some("alsa_input.usb-mic")
        ));
        assert!(is_virtual_or_pseudo_audio_device("Monitor of HDMI"));
        assert!(is_virtual_or_pseudo_audio_device("Dummy Output"));
        assert!(is_virtual_or_pseudo_audio_device("auto_null"));
        assert!(is_dummy_or_null_sink("Dummy Output", Some("auto_null")));
        assert!(!is_dummy_or_null_sink(
            "USB Headset",
            Some("alsa_output.usb")
        ));
        assert!(is_virtual_audio_device_hint(
            "Easy Effects Source",
            Some("easyeffects_source")
        ));
        assert!(!is_virtual_or_pseudo_audio_device("Easy Effects Source"));
        assert!(is_denoised_virtual_mic(
            "Easy Effects Source",
            Some("easyeffects_source")
        ));
        assert!(is_denoised_virtual_mic("NoiseTorch Microphone", None));
        assert!(is_denoised_virtual_mic("NVIDIA Broadcast", None));
        assert!(!is_denoised_virtual_mic(
            "USB Condenser Mic",
            Some("alsa_input.usb-mic")
        ));
    }

    #[test]
    fn resolve_preferred_or_fallback_device_handles_exact_fallback_and_empty() {
        assert!(resolve_preferred_or_fallback_device(&[], Some("USB Headset")).is_none());

        let mk_dir =
            |name: &str, direction: AudioDeviceDirection, is_default: bool| AudioDeviceInfo {
                name: name.to_owned(),
                direction,
                is_default,
                node_name: None,
                is_virtual: false,
            };

        let virtual_only = vec![
            mk_dir("null", AudioDeviceDirection::Output, true),
            mk_dir("  ", AudioDeviceDirection::Output, false),
        ];
        assert!(resolve_preferred_or_fallback_device(&virtual_only, Some("USB Headset")).is_none());

        let devices = vec![
            mk_dir("null", AudioDeviceDirection::Output, false),
            mk_dir("USB Headset", AudioDeviceDirection::Output, false),
            mk_dir("Built-in Speakers", AudioDeviceDirection::Output, true),
        ];

        // Exact match selected without fallback.
        assert_eq!(
            resolve_preferred_or_fallback_device(&devices, Some("usb headset")),
            Some(ResolvedAudioDevice {
                name: "USB Headset".to_owned(),
                fell_back: false,
            })
        );

        // Missing preferred device falls back to default with fell_back == true.
        assert_eq!(
            resolve_preferred_or_fallback_device(&devices, Some("Bluetooth Earbuds")),
            Some(ResolvedAudioDevice {
                name: "Built-in Speakers".to_owned(),
                fell_back: true,
            })
        );

        // System Default / None selects default with fell_back == false.
        assert_eq!(
            resolve_preferred_or_fallback_device(&devices, None),
            Some(ResolvedAudioDevice {
                name: "Built-in Speakers".to_owned(),
                fell_back: false,
            })
        );
        assert_eq!(
            resolve_preferred_or_fallback_device(&devices, Some("System Default")),
            Some(ResolvedAudioDevice {
                name: "Built-in Speakers".to_owned(),
                fell_back: false,
            })
        );

        // When no device is marked default, falls back to first valid non-virtual device.
        let no_default = vec![
            mk_dir("null", AudioDeviceDirection::Input, true),
            mk_dir("Analog Mic", AudioDeviceDirection::Input, false),
            mk_dir("Webcam Mic", AudioDeviceDirection::Input, false),
        ];
        assert_eq!(
            resolve_preferred_or_fallback_device(&no_default, Some("Missing Mic")),
            Some(ResolvedAudioDevice {
                name: "Analog Mic".to_owned(),
                fell_back: true,
            })
        );
    }

    #[test]
    fn virtual_audio_device_filter_handles_speex_consistently() {
        for pseudo in [
            "speex",
            "speexrate",
            "speex:rate",
            "Speex DSP",
            "Speex Resampler",
        ] {
            assert!(
                is_virtual_or_pseudo_audio_device(pseudo),
                "expected `{pseudo}` to be filtered as virtual/pseudo"
            );
        }
        for physical in [
            "USB Condenser Mic",
            "Front Headphone Jack",
            "Speexy Audio DAC",
        ] {
            assert!(
                !is_virtual_or_pseudo_audio_device(physical),
                "expected `{physical}` to be kept as physical"
            );
        }
    }
}
