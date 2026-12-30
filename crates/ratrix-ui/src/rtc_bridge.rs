//! Pure UI-facing RTC, hardware, screenshare, and video frame boundary for `ratrix-ui`.
//!
//! Mirrors `desktop_bridge.rs`: zero `tokio`, zero `matrix-sdk`, zero `ratrix-rtc`, and zero
//! `ratrix-media` dependencies live inside `ratrix-ui`. The composition root (`crates/ratrix`)
//! adapts `ratrix-rtc` and `ratrix-media` over these DTOs and bounded `flume` channels.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

use serde::{Deserialize, Serialize};

/// Bounded channel capacity for GPUI foreground -> RTC host commands.
pub const RTC_VIEW_CMD_CAPACITY: usize = 128;

/// Bounded channel capacity for RTC host -> GPUI foreground events.
pub const RTC_VIEW_EVT_CAPACITY: usize = 256;

/// Minimum allowed screenshare video max bitrate (`250 kbps`).
pub const MIN_BITRATE_BPS: u64 = 250_000;

/// Maximum allowed screenshare video max bitrate (`25 Mbps`).
pub const MAX_BITRATE_BPS: u64 = 25_000_000;

/// Minimum per-participant audio gain (`0.0` = 0%).
pub const MIN_PARTICIPANT_VOL: f32 = 0.0;

/// Maximum per-participant audio gain (`2.0` = 200%).
pub const MAX_PARTICIPANT_VOL: f32 = 2.0;

/// Silence floor in dBFS matching `ratrix-media`.
pub const UI_SILENCE_DBFS: f32 = -120.0;

/// Visual meter floor in dBFS for live monochrome RMS meter rendering.
pub const UI_METER_FLOOR_DBFS: f32 = -80.0;

/// Maximum video frame edge accepted across the UI bridge.
pub const MAX_UI_VIDEO_DIM: u32 = 16_384;

/// Synthetic stream key identifying the local screenshare preview in `VideoViewport`.
pub const LOCAL_PREVIEW_PARTICIPANT_ID: &str = "__ratrix_local_preview__";
pub const LOCAL_PREVIEW_TRACK_ID: &str = "local-screenshare";

/// Canonical key used in `RatrixShell` and `VideoViewport` for the local screenshare preview.
#[inline]
pub fn local_preview_stream_key() -> (String, String) {
    (
        LOCAL_PREVIEW_PARTICIPANT_ID.to_owned(),
        LOCAL_PREVIEW_TRACK_ID.to_owned(),
    )
}

/// Returns `true` when `key` identifies the local screenshare preview stream.
#[inline]
pub fn is_local_preview_stream_key(key: &(String, String)) -> bool {
    key.0 == LOCAL_PREVIEW_PARTICIPANT_ID && key.1 == LOCAL_PREVIEW_TRACK_ID
}

/// Broad GPU architecture classification for UI renderer selection and encoder hints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiGpuClass {
    Integrated,
    Discrete,
    Other,
}

impl UiGpuClass {
    #[inline]
    pub const fn tag(self) -> &'static str {
        match self {
            Self::Integrated => "[iGPU]",
            Self::Discrete => "[dGPU]",
            Self::Other => "[OTHER]",
        }
    }

    #[inline]
    pub const fn tradeoff_description(self) -> &'static str {
        match self {
            Self::Integrated => {
                "Recommended for gaming — keeps dedicated GPU VRAM and clocks completely untouched."
            }
            Self::Discrete => {
                "Extra headroom for multi-monitor high-refresh setups; reserves small dGPU VRAM and keeps clocks active."
            }
            Self::Other => {
                "Fallback or virtual display adapter; lower performance for high-refresh rendering."
            }
        }
    }
}

/// Known PCI GPU vendor identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiGpuVendor {
    Intel,
    Amd,
    Nvidia,
    Other(u32),
}

impl UiGpuVendor {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Intel => "Intel",
            Self::Amd => "AMD",
            Self::Nvidia => "NVIDIA",
            Self::Other(_) => "Other",
        }
    }
}

/// Deduplicates and formats a UI GPU adapter display name with its vendor label.
///
/// Only prepends the vendor name when the adapter string does not already start
/// with it (case-insensitively), and collapses repeated leading vendor prefixes.
pub fn format_ui_gpu_display_name(vendor: UiGpuVendor, adapter_name: &str) -> String {
    let trimmed = adapter_name.trim();
    if trimmed.is_empty() {
        return match vendor {
            UiGpuVendor::Other(_) => "Unknown GPU".to_owned(),
            _ => format!("{} GPU", vendor.label()),
        };
    }

    let vendor_label = match vendor {
        UiGpuVendor::Other(_) => return trimmed.to_owned(),
        _ => vendor.label(),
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

/// Probed host graphics adapter metadata exposed to `ratrix-ui`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiGpuInfo {
    pub id: String,
    pub name: String,
    pub vendor: UiGpuVendor,
    pub vendor_id: u32,
    pub device_id: u32,
    pub class: UiGpuClass,
    pub dedicated_vram_mb: Option<u64>,
    pub driver_name: Option<String>,
    pub tradeoff_description: String,
}

/// Selectable screenshare video codecs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum UiVideoCodec {
    H264,
    Vp8,
    Vp9,
    Av1,
}

impl UiVideoCodec {
    pub const ALL: [Self; 4] = [Self::H264, Self::Vp8, Self::Vp9, Self::Av1];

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

/// Screenshare encoder backend identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UiEncoderBackend {
    Nvenc,
    Vaapi,
    MediaFoundation,
    Software,
}

impl UiEncoderBackend {
    #[inline]
    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::Nvenc => "NVENC",
            Self::Vaapi => "VA-API",
            Self::MediaFoundation => "MF-HW",
            Self::Software => "SW",
        }
    }

    #[inline]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Nvenc => "NVIDIA NVENC (Hardware)",
            Self::Vaapi => "VA-API Hardware (Intel / AMD)",
            Self::MediaFoundation => "Windows Media Foundation (Hardware)",
            Self::Software => "CPU Software Fallback (OpenH264 / libvpx / SVT)",
        }
    }

    #[inline]
    pub const fn is_hardware(self) -> bool {
        !matches!(self, Self::Software)
    }
}

/// Probed local video encoder entry presented in Encoder Rack and Settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiEncoderCapability {
    pub backend: UiEncoderBackend,
    pub display_name: String,
    pub gpu_id: Option<String>,
    pub gpu_class: Option<UiGpuClass>,
    pub supported_codecs: Vec<UiVideoCodec>,
    pub vram_fps_tradeoff: String,
    pub is_hardware: bool,
    pub available: bool,
}

/// Discoverable local audio input or output device surfaced in `Settings → Audio`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiAudioDeviceInfo {
    pub name: String,
    pub is_default: bool,
    /// Stable backend node identifier when available (e.g., PipeWire `node.name`).
    pub node_name: Option<String>,
    /// `true` for virtual/DSP/null audio endpoints (EasyEffects, NoiseTorch, Broadcast, etc.).
    pub is_virtual: bool,
}

/// Returns `true` when `device_name` matches a known Linux ALSA virtual
/// utility, resampler, bridge plugin, monitor pseudo-source, or dummy/null sink
/// while guarding against false positives on real hardware names such as
/// `"Front Headphone Jack"` or `"Easy Effects Source"`.
pub fn is_virtual_alsa_plugin(device_name: &str) -> bool {
    let trimmed = device_name.trim();
    if trimmed.is_empty() {
        return false;
    }

    let lower = trimmed.to_ascii_lowercase();

    if lower == "null"
        || lower == "auto_null"
        || lower.starts_with("auto_null.")
        || lower.ends_with(".monitor")
        || lower.starts_with("monitor of ")
        || lower.contains("dummy output")
        || lower.contains("discard all samples")
        || lower.contains("generate zero samples")
        || lower.contains("libav/ffmpeg")
        || lower.contains("rate converter plugin")
        || lower.contains("speex resampler")
        || lower.contains("speex dsp")
        || lower.contains("channel upmix")
        || lower.contains("channel downmix")
        || lower.contains("jack audio connection kit")
        || lower.contains("open sound system")
    {
        return true;
    }

    const LEADING_PLUGIN_TOKENS: &[&str] = &[
        "lavrate",
        "samplerate",
        "speexrate",
        "speex",
        "upmix",
        "vdownmix",
        "oss",
        "jack",
    ];

    LEADING_PLUGIN_TOKENS
        .iter()
        .any(|token| starts_with_standalone_token(&lower, token))
}

/// Returns `true` for dummy/null audio sinks (`"null"`, `"auto_null"`, `"Dummy Output"`, etc.).
pub fn is_dummy_or_null_output(dev: &UiAudioDeviceInfo) -> bool {
    let matches_dummy = |raw: &str| {
        let low = raw.trim().to_ascii_lowercase();
        low == "null"
            || low == "auto_null"
            || low.starts_with("auto_null.")
            || low.contains("dummy output")
            || low.contains("discard all samples")
            || low.contains("generate zero samples")
    };
    matches_dummy(&dev.name) || dev.node_name.as_deref().is_some_and(matches_dummy)
}

/// Returns `true` when an input device likely already runs noise suppression
/// (EasyEffects source, NoiseTorch, DeepFilterNet, RNNoise, NVIDIA Broadcast, Krisp).
pub fn is_denoised_virtual_mic(dev: &UiAudioDeviceInfo) -> bool {
    const TOKENS: &[&str] = &[
        "easyeffects_source",
        "easyeffects source",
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
    matches(&dev.name) || dev.node_name.as_deref().is_some_and(matches)
}

/// Returns `Some(active_mic_name)` when built-in RNNoise is enabled while the
/// active microphone already looks like a virtual denoised mic.
pub fn should_warn_double_noise_suppression(
    inputs: &[UiAudioDeviceInfo],
    selected_input: Option<&str>,
    ns_enabled: bool,
) -> Option<String> {
    if !ns_enabled {
        return None;
    }
    let active = selected_input
        .and_then(|sel| inputs.iter().find(|d| d.name == sel))
        .or_else(|| inputs.iter().find(|d| d.is_default))?;
    is_denoised_virtual_mic(active).then(|| active.name.clone())
}

/// Returns `true` when the active output is a dummy/null sink or when only
/// dummy/null sinks are available.
pub fn should_warn_dummy_output(
    outputs: &[UiAudioDeviceInfo],
    selected_output: Option<&str>,
) -> bool {
    if outputs.is_empty() {
        return false;
    }
    if outputs.iter().all(is_dummy_or_null_output) {
        return true;
    }
    let active = selected_output
        .and_then(|sel| outputs.iter().find(|d| d.name == sel))
        .or_else(|| outputs.iter().find(|d| d.is_default));
    active.is_some_and(is_dummy_or_null_output)
}

fn starts_with_standalone_token(lower: &str, token: &str) -> bool {
    let Some(rest) = lower.strip_prefix(token) else {
        return false;
    };
    rest.chars()
        .next()
        .is_none_or(|c| !c.is_ascii_alphanumeric())
}

/// Filters `devices` for display in `Settings → Audio`.
///
/// - When `show_raw_alsa` is `true`, returns all devices unchanged.
/// - When `show_raw_alsa` is `false`, hides entries classified by
///   [`is_virtual_alsa_plugin`], except any device matching `selected_name` so
///   the active selection is never orphaned.
/// - If filtering would leave zero devices from a non-empty list, falls back
///   to returning all `devices` so the picker is never empty.
pub fn filter_visible_audio_devices<'a>(
    devices: &'a [UiAudioDeviceInfo],
    selected_name: Option<&str>,
    show_raw_alsa: bool,
) -> Vec<&'a UiAudioDeviceInfo> {
    if show_raw_alsa {
        return devices.iter().collect();
    }

    let filtered: Vec<&'a UiAudioDeviceInfo> = devices
        .iter()
        .filter(|dev| {
            selected_name == Some(dev.name.as_str()) || !is_virtual_alsa_plugin(&dev.name)
        })
        .collect();

    if filtered.is_empty() && !devices.is_empty() {
        devices.iter().collect()
    } else {
        filtered
    }
}

/// Aggregated GPU, encoder, and audio device capabilities probed at startup.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UiHardwareCapabilities {
    pub gpus: Vec<UiGpuInfo>,
    pub encoders: Vec<UiEncoderCapability>,
    pub audio_inputs: Vec<UiAudioDeviceInfo>,
    pub audio_outputs: Vec<UiAudioDeviceInfo>,
    pub should_prompt_gpu_selection: bool,
    pub recommended_ui_gpu_id: Option<String>,
}

impl UiHardwareCapabilities {
    /// Returns ONLY locally available encoders with at least one supported codec.
    pub fn available_encoders(&self) -> Vec<&UiEncoderCapability> {
        self.encoders
            .iter()
            .filter(|e| e.available && !e.supported_codecs.is_empty())
            .collect()
    }

    /// Filters available encoders to backends supporting `codec`.
    pub fn available_encoders_for_codec(&self, codec: UiVideoCodec) -> Vec<&UiEncoderCapability> {
        self.available_encoders()
            .into_iter()
            .filter(|e| e.supported_codecs.contains(&codec))
            .collect()
    }

    /// Returns `true` when at least one available *hardware* encoder supports `codec`.
    #[inline]
    pub fn has_hardware_codec(&self, codec: UiVideoCodec) -> bool {
        self.encoders
            .iter()
            .any(|e| e.available && e.is_hardware && e.supported_codecs.contains(&codec))
    }

    /// Returns whether `codec` is selectable for screensharing on this host.
    ///
    /// `AV1` is strictly hardware-gated so GPUs without HW AV1 (e.g. Turing GTX 1650 SUPER)
    /// do not expose AV1 as an active option.
    #[inline]
    pub fn is_codec_selectable(&self, codec: UiVideoCodec) -> bool {
        match codec {
            UiVideoCodec::Av1 => self.has_hardware_codec(UiVideoCodec::Av1),
            UiVideoCodec::H264 | UiVideoCodec::Vp8 | UiVideoCodec::Vp9 => {
                !self.available_encoders_for_codec(codec).is_empty()
            }
        }
    }

    /// Returns the ordered list of screenshare codecs selectable for this host/runtime.
    pub fn selectable_codecs(&self) -> Vec<UiVideoCodec> {
        UiVideoCodec::ALL
            .into_iter()
            .filter(|&codec| self.is_codec_selectable(codec))
            .collect()
    }

    /// Resolves which encoder backend would actually be selected for `(preferred, codec)`.
    pub fn resolve_active_encoder(
        &self,
        preferred: Option<UiEncoderBackend>,
        codec: UiVideoCodec,
    ) -> Option<&UiEncoderCapability> {
        let mut candidates = self.available_encoders_for_codec(codec);
        candidates.sort_by_key(|e| {
            (
                if e.is_hardware { 0u8 } else { 1u8 },
                match e.backend {
                    UiEncoderBackend::Nvenc => 0u8,
                    UiEncoderBackend::Vaapi => 1u8,
                    UiEncoderBackend::MediaFoundation => 2u8,
                    UiEncoderBackend::Software => 3u8,
                },
            )
        });
        if let Some(pref) = preferred {
            if let Some(found) = candidates.iter().find(|e| e.backend == pref) {
                return Some(*found);
            }
        }
        candidates.into_iter().next()
    }

    pub fn gpu_by_id(&self, id: &str) -> Option<&UiGpuInfo> {
        self.gpus.iter().find(|g| g.id == id)
    }
}

/// Snapshot of the actual active GPUI window renderer adapter (updated on startup, tray window
/// recreation, and GPU device-loss recovery).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiActiveRendererInfo {
    pub adapter_name: String,
    pub backend: String,
    pub device_type: String,
    pub driver_name: String,
    pub driver_info: String,
    pub is_software_fallback: bool,
}

/// Callback supplied by the host binary to query the live active GPUI renderer adapter.
pub type ActiveRendererProviderFn =
    std::sync::Arc<dyn Fn() -> Option<UiActiveRendererInfo> + Send + Sync>;

/// Returns `true` when an adapter or driver string matches a known CPU software rasterizer.
pub fn is_software_renderer_name(text: &str) -> bool {
    if text.is_empty() {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    [
        "llvmpipe",
        "lavapipe",
        "microsoft basic render driver",
        "softpipe",
        "swrast",
        "swiftshader",
        "mesa offscreen",
    ]
    .iter()
    .any(|token| lower.contains(token))
}

impl UiActiveRendererInfo {
    /// Builds an active renderer snapshot from GPUI's `Window::gpu_specs()` fallback (e.g. Windows
    /// Direct3D 11 or non-wgpu test windows).
    pub fn from_gpui_specs(specs: gpui::GpuSpecs, backend: impl Into<String>) -> Self {
        let is_software_fallback = specs.is_software_emulated
            || is_software_renderer_name(&specs.device_name)
            || is_software_renderer_name(&specs.driver_name)
            || is_software_renderer_name(&specs.driver_info);
        let device_type = if is_software_fallback {
            "CPU".to_owned()
        } else {
            "GPU".to_owned()
        };
        Self {
            adapter_name: specs.device_name,
            backend: backend.into(),
            device_type,
            driver_name: specs.driver_name,
            driver_info: specs.driver_info,
            is_software_fallback,
        }
    }

    /// Formatted `<Adapter Name> · <Backend>` summary for Settings -> Graphics.
    pub fn display_summary(&self) -> String {
        let name = self.adapter_name.trim();
        let backend = self.backend.trim();
        match (name.is_empty(), backend.is_empty()) {
            (false, false) => format!("{name} · {backend}"),
            (false, true) => name.to_owned(),
            (true, false) => backend.to_owned(),
            (true, true) => "Unknown Adapter".to_owned(),
        }
    }
}

/// Persisted UI GPU and default encoder preferences surfaced to Settings and First-Launch modal.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UiGraphicsPrefs {
    pub selected_ui_gpu_id: Option<String>,
    pub selected_ui_gpu_device_id: Option<u32>,
    pub gpu_prompt_completed: bool,
    pub active_startup_ui_gpu_id: Option<String>,
    pub default_encoder_backend: Option<UiEncoderBackend>,
    pub default_screenshare_codec: Option<UiVideoCodec>,
}

impl UiGraphicsPrefs {
    /// True when the saved UI renderer GPU differs from the adapter active for this process.
    #[inline]
    pub fn restart_required(&self) -> bool {
        self.selected_ui_gpu_id != self.active_startup_ui_gpu_id
    }
}

/// Voice fidelity profile selector (`SPEC.md` §4.4).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiVoiceProfile {
    StudioPure,
    #[default]
    Balanced,
}

impl UiVoiceProfile {
    pub const ALL: [Self; 2] = [Self::StudioPure, Self::Balanced];

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::StudioPure => "Headphones & Studio Mic",
            Self::Balanced => "Speakers & Everyday Calls",
        }
    }

    #[inline]
    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::StudioPure => "[96K · RAW]",
            Self::Balanced => "[48K · AEC3]",
        }
    }
}

/// Microphone transmission gating mode.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum UiVoiceInputMode {
    VoiceActivity {
        threshold_dbfs: f32,
        holdover_ms: u32,
        auto_sensitivity: bool,
    },
    OpenMic,
    PushToTalk {
        release_delay_ms: u32,
    },
}

impl Default for UiVoiceInputMode {
    fn default() -> Self {
        Self::VoiceActivity {
            threshold_dbfs: -42.0,
            holdover_ms: 250,
            auto_sensitivity: true,
        }
    }
}

impl UiVoiceInputMode {
    #[inline]
    pub const fn short_tag(self) -> &'static str {
        match self {
            Self::VoiceActivity { .. } => "VAD",
            Self::OpenMic => "OPEN MIC",
            Self::PushToTalk { .. } => "PTT",
        }
    }
}

/// Global Push-to-Talk shortcut configuration & live OS portal/Raw Input binding state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiPttConfig {
    pub preferred_trigger: String,
    pub bound_trigger: Option<String>,
    pub backend_status: String,
}

impl Default for UiPttConfig {
    fn default() -> Self {
        #[cfg(target_os = "linux")]
        let default_trigger = "Control+Alt+v".to_owned();
        #[cfg(target_os = "windows")]
        let default_trigger = "F13".to_owned();

        Self {
            preferred_trigger: default_trigger,
            bound_trigger: None,
            backend_status: "STANDBY".to_owned(),
        }
    }
}

/// Throttled (~20 Hz) microphone RMS/peak meter snapshot for `Settings → Audio` & call stage.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiMicMeter {
    pub rms_dbfs: f32,
    pub peak_dbfs: f32,
    pub gate_open: bool,
    pub testing_idle_mic: bool,
}

impl Default for UiMicMeter {
    fn default() -> Self {
        Self {
            rms_dbfs: UI_SILENCE_DBFS,
            peak_dbfs: UI_SILENCE_DBFS,
            gate_open: false,
            testing_idle_mic: false,
        }
    }
}

/// Screenshare resolution preset.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UiResolutionPreset {
    P720,
    #[default]
    P1080,
    P1440,
    Native,
}

impl UiResolutionPreset {
    pub const ALL: [Self; 4] = [Self::P720, Self::P1080, Self::P1440, Self::Native];

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::P720 => "720P",
            Self::P1080 => "1080P",
            Self::P1440 => "1440P",
            Self::Native => "NATIVE",
        }
    }
}

/// Screenshare frame rate preset.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UiFrameRatePreset {
    Fps15 = 15,
    #[default]
    Fps30 = 30,
    Fps60 = 60,
}

impl UiFrameRatePreset {
    pub const ALL: [Self; 3] = [Self::Fps15, Self::Fps30, Self::Fps60];

    #[inline]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Fps15 => "15 FPS",
            Self::Fps30 => "30 FPS",
            Self::Fps60 => "60 FPS",
        }
    }
}

/// Discoverable screen/window capture target for Encoder Rack selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCaptureTarget {
    pub id: String,
    pub name: String,
    pub kind_tag: String,
    pub resolution_label: Option<String>,
}

/// Discoverable isolated application/system audio source for `SCREEN_SHARE_AUDIO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiAppAudioTarget {
    pub id: String,
    pub display_name: String,
    pub binary_name: Option<String>,
    pub is_system_loopback: bool,
}

/// Grouped active audio-producing application entry for selective per-app screenshare audio.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiAudioAppEntry {
    pub app_id: String,
    pub display_name: String,
    pub stream_count: usize,
    pub binary_name: Option<String>,
}

/// Mode controlling which desktop applications are captured in screenshare system audio.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiScreenshareAudioFilterMode {
    /// All Desktop Audio minus unchecked apps (Ratrix & EasyEffects always excluded).
    #[default]
    ExcludeApps,
    /// Selected Apps Only (silences everything else; Ratrix & EasyEffects always excluded).
    IncludeApps,
}

impl UiScreenshareAudioFilterMode {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::ExcludeApps => "[ALL APPS (EXCLUDE)]",
            Self::IncludeApps => "[ONLY SELECTED (INCLUDE)]",
        }
    }
}

/// Pure UI mirror of per-app screenshare audio filter (`mode` + normalized `app_ids`).
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
pub struct UiScreenshareAudioFilter {
    pub mode: UiScreenshareAudioFilterMode,
    pub app_ids: Vec<String>,
}

impl UiScreenshareAudioFilter {
    /// Normalizes, deduplicates, and sorts `app_ids` (also refusing Ratrix/EasyEffects IDs).
    pub fn sanitized(&self) -> Self {
        let mut set = BTreeSet::new();
        for raw in &self.app_ids {
            let low = raw.trim().to_ascii_lowercase();
            let stripped = low.strip_suffix(".exe").unwrap_or(&low).trim();
            if stripped.is_empty()
                || stripped == "ratrix"
                || stripped == "easyeffects"
                || stripped.starts_with("ee_soe_")
                || stripped.starts_with("ee_sie_")
                || stripped.starts_with("easyeffects_")
                || stripped.contains("ratrix-")
            {
                continue;
            }
            set.insert(stripped.to_owned());
        }
        Self {
            mode: self.mode,
            app_ids: set.into_iter().collect(),
        }
    }

    /// Returns `true` when `app_id` is currently captured (checked) under this filter.
    pub fn is_app_checked(&self, app_id: &str) -> bool {
        let canon = app_id.trim().to_ascii_lowercase();
        if canon.is_empty() {
            return false;
        }
        let listed = self
            .app_ids
            .iter()
            .any(|id| id.eq_ignore_ascii_case(&canon));
        match self.mode {
            UiScreenshareAudioFilterMode::ExcludeApps => !listed,
            UiScreenshareAudioFilterMode::IncludeApps => listed,
        }
    }

    /// Toggles whether `app_id` is captured under the current mode and returns the new checked state.
    pub fn toggle_app(&mut self, app_id: &str) -> bool {
        *self = self.sanitized();
        let canon = app_id.trim().to_ascii_lowercase();
        if canon.is_empty() {
            return false;
        }
        let currently_checked = self.is_app_checked(&canon);
        let next_checked = !currently_checked;
        let should_list = match self.mode {
            UiScreenshareAudioFilterMode::ExcludeApps => !next_checked,
            UiScreenshareAudioFilterMode::IncludeApps => next_checked,
        };
        if should_list {
            if let Err(idx) = self.app_ids.binary_search(&canon) {
                self.app_ids.insert(idx, canon.clone());
            }
        } else if let Ok(idx) = self.app_ids.binary_search(&canon) {
            self.app_ids.remove(idx);
        }
        *self = self.sanitized();
        self.is_app_checked(&canon)
    }

    /// Compact summary badge text for active screenshare controls.
    pub fn short_summary(&self) -> String {
        match self.mode {
            UiScreenshareAudioFilterMode::ExcludeApps => {
                if self.app_ids.is_empty() {
                    "ALL APPS".to_owned()
                } else {
                    format!("ALL -{}", self.app_ids.len())
                }
            }
            UiScreenshareAudioFilterMode::IncludeApps => {
                format!("ONLY {}", self.app_ids.len())
            }
        }
    }
}

/// Identifies one of the two capture slots in Dual-App screenshare mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiDualShareSlot {
    SlotA,
    SlotB,
}

impl UiDualShareSlot {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::SlotA => "APP A",
            Self::SlotB => "APP B",
        }
    }
}

/// Corner placement for Dual-App Picture-in-Picture inset.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiPipCorner {
    TopLeft,
    TopRight,
    BottomLeft,
    #[default]
    BottomRight,
}

impl UiPipCorner {
    pub const ALL: [Self; 4] = [
        Self::TopLeft,
        Self::TopRight,
        Self::BottomLeft,
        Self::BottomRight,
    ];

    #[inline]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::TopLeft => "TL",
            Self::TopRight => "TR",
            Self::BottomLeft => "BL",
            Self::BottomRight => "BR",
        }
    }

    #[inline]
    pub const fn next(self) -> Self {
        match self {
            Self::TopLeft => Self::TopRight,
            Self::TopRight => Self::BottomRight,
            Self::BottomRight => Self::BottomLeft,
            Self::BottomLeft => Self::TopLeft,
        }
    }
}

/// Inset scale preset for Dual-App Picture-in-Picture.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiPipScale {
    Small,
    #[default]
    Medium,
    Large,
}

/// Streamer-side Dual-App screenshare layout mode.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiDualShareLayout {
    #[default]
    SideBySide,
    TopBottom,
    FocusSide,
    PictureInPicture {
        corner: UiPipCorner,
        scale: UiPipScale,
    },
}

impl UiDualShareLayout {
    #[inline]
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::SideBySide => "50/50",
            Self::TopBottom => "STACK",
            Self::FocusSide => "70/30",
            Self::PictureInPicture { .. } => "PiP",
        }
    }

    #[inline]
    pub const fn rack_label(self) -> &'static str {
        match self {
            Self::SideBySide => "[50/50 SIDE]",
            Self::TopBottom => "[50/50 STACK]",
            Self::FocusSide => "[70/30 FOCUS]",
            Self::PictureInPicture { .. } => "[PIP]",
        }
    }

    #[inline]
    pub const fn is_pip(self) -> bool {
        matches!(self, Self::PictureInPicture { .. })
    }

    #[inline]
    pub const fn pip_corner(self) -> UiPipCorner {
        match self {
            Self::PictureInPicture { corner, .. } => corner,
            _ => UiPipCorner::BottomRight,
        }
    }
}

/// Live focus mode override for Dual-App screenshare (`Composite`, `SoloA`, `SoloB`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiDualShareFocusMode {
    #[default]
    Composite,
    SoloA,
    SoloB,
}

/// Live capture health status of one Dual-App slot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiDualShareSlotStatus {
    #[default]
    Waiting,
    Active,
    PausedMinimized,
}

impl UiDualShareSlotStatus {
    #[inline]
    pub const fn is_paused(self) -> bool {
        matches!(self, Self::PausedMinimized)
    }
}

/// Pure UI mirror of Dual-App simultaneous screenshare configuration.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct UiDualShareConfig {
    pub enabled: bool,
    pub layout: UiDualShareLayout,
    pub focus_mode: UiDualShareFocusMode,
    pub swapped: bool,
    pub slot_a_target_id: Option<String>,
    pub slot_b_target_id: Option<String>,
    pub slot_a_label: Option<String>,
    pub slot_b_label: Option<String>,
    pub slot_a_status: UiDualShareSlotStatus,
    pub slot_b_status: UiDualShareSlotStatus,
}

impl UiDualShareConfig {
    #[inline]
    pub const fn has_paused_slot(&self) -> bool {
        self.enabled && (self.slot_a_status.is_paused() || self.slot_b_status.is_paused())
    }
}

/// Resolution-matched auto bitrate (kbps) used when [`QuickShareDefaults::bitrate_kbps`] is `None`.
#[inline]
pub const fn quick_share_auto_bitrate_kbps(resolution: UiResolutionPreset) -> u32 {
    match resolution {
        UiResolutionPreset::P720 => 3_500,
        UiResolutionPreset::P1080 => 6_000,
        UiResolutionPreset::P1440 => 9_500,
        UiResolutionPreset::Native => 12_000,
    }
}

/// Returns `true` when `id` is a valid monitor-only capture target identifier (rejecting window
/// and generic portal targets so Quick-Share is strictly locked to entire-screen capture).
#[inline]
pub fn is_valid_quick_share_monitor_id(id: &str) -> bool {
    let trimmed = id.trim();
    if trimmed.is_empty() {
        return false;
    }
    let low = trimmed.to_ascii_lowercase();
    !low.starts_with("window:")
        && !low.starts_with("x11:window:")
        && low != "xdg-portal-picker"
        && !low.contains("portal picker")
}

/// Persisted defaults for direct one-keybind entire-screen sharing (`Toggle Screenshare`).
///
/// Backward-compatible serde defaults guarantee older `rtc_prefs.json` files hydrate cleanly.
/// Capture mode is strictly locked to entire screen (never single-window or dual-app).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuickShareDefaults {
    #[serde(default = "QuickShareDefaults::default_resolution")]
    pub resolution: UiResolutionPreset,
    #[serde(default = "QuickShareDefaults::default_fps")]
    pub fps: UiFrameRatePreset,
    /// `None` = Auto (matches resolution: 720p -> 3500, 1080p -> 6000, 1440p -> 9500, Native -> 12000 kbps).
    #[serde(default)]
    pub bitrate_kbps: Option<u32>,
    #[serde(default = "QuickShareDefaults::default_include_system_audio")]
    pub include_system_audio: bool,
    /// `None` = Auto (H.264 default, or first selectable codec).
    #[serde(default)]
    pub codec: Option<UiVideoCodec>,
    /// `None` = Auto (best available hardware encoder: NVENC/VAAPI/MF -> Software fallback).
    #[serde(default)]
    pub encoder_backend: Option<UiEncoderBackend>,
    /// Optional default monitor ID on X11/Windows (strictly monitor-only).
    #[serde(default)]
    pub default_monitor_id: Option<String>,
    /// Persisted Linux Wayland `persist_mode = 2` monitor-only XDG ScreenCast restore token.
    #[serde(default)]
    pub wayland_quick_share_restore_token: Option<String>,
}

impl Default for QuickShareDefaults {
    fn default() -> Self {
        Self {
            resolution: Self::default_resolution(),
            fps: Self::default_fps(),
            bitrate_kbps: None,
            include_system_audio: Self::default_include_system_audio(),
            codec: None,
            encoder_backend: None,
            default_monitor_id: None,
            wayland_quick_share_restore_token: None,
        }
    }
}

impl QuickShareDefaults {
    #[inline]
    const fn default_resolution() -> UiResolutionPreset {
        UiResolutionPreset::Native
    }

    #[inline]
    const fn default_fps() -> UiFrameRatePreset {
        UiFrameRatePreset::Fps30
    }

    #[inline]
    const fn default_include_system_audio() -> bool {
        true
    }

    /// Returns a sanitized copy with bitrate clamped to valid bounds, non-monitor target IDs
    /// rejected, and empty restore tokens normalized to `None`.
    pub fn sanitized(&self) -> Self {
        let min_kbps = (MIN_BITRATE_BPS / 1_000) as u32;
        let max_kbps = (MAX_BITRATE_BPS / 1_000) as u32;
        let bitrate_kbps = self.bitrate_kbps.map(|k| k.clamp(min_kbps, max_kbps));
        let default_monitor_id = self
            .default_monitor_id
            .as_deref()
            .map(str::trim)
            .filter(|id| is_valid_quick_share_monitor_id(id))
            .map(str::to_owned);
        let wayland_quick_share_restore_token = self
            .wayland_quick_share_restore_token
            .as_deref()
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .map(str::to_owned);
        Self {
            resolution: self.resolution,
            fps: self.fps,
            bitrate_kbps,
            include_system_audio: self.include_system_audio,
            codec: self.codec,
            encoder_backend: self.encoder_backend,
            default_monitor_id,
            wayland_quick_share_restore_token,
        }
    }

    #[inline]
    pub fn sanitize_in_place(&mut self) {
        *self = self.sanitized();
    }

    /// Effective bitrate in kbps (explicit override clamped to valid bounds, or resolution-matched Auto).
    #[inline]
    pub fn effective_bitrate_kbps(&self) -> u32 {
        let min_kbps = (MIN_BITRATE_BPS / 1_000) as u32;
        let max_kbps = (MAX_BITRATE_BPS / 1_000) as u32;
        match self.bitrate_kbps {
            Some(kbps) => kbps.clamp(min_kbps, max_kbps),
            None => quick_share_auto_bitrate_kbps(self.resolution),
        }
    }

    /// Effective bitrate in bps for `UiScreenshareConfig::max_bitrate_bps`.
    #[inline]
    pub fn effective_bitrate_bps(&self) -> u64 {
        u64::from(self.effective_bitrate_kbps()) * 1_000
    }

    /// Resolves the monitor target ID to capture on X11/Windows, falling back to the primary
    /// (first enumerated) monitor if `default_monitor_id` is unset or disconnected.
    /// Strictly ignores `WINDOW` and `PORTAL` targets.
    pub fn resolve_monitor_target_id<'a>(&self, targets: &'a [UiCaptureTarget]) -> Option<&'a str> {
        let monitors: Vec<&UiCaptureTarget> =
            targets.iter().filter(|t| t.kind_tag == "MONITOR").collect();
        if monitors.is_empty() {
            return None;
        }
        if let Some(saved) = self
            .default_monitor_id
            .as_deref()
            .map(str::trim)
            .filter(|id| is_valid_quick_share_monitor_id(id))
        {
            if let Some(found) = monitors.iter().find(|m| m.id == saved) {
                return Some(found.id.as_str());
            }
        }
        Some(monitors[0].id.as_str())
    }

    /// Builds a validated entire-screen [`UiScreenshareConfig`] from these Quick-Share defaults
    /// reconciled against host `hardware` and discovered `targets`.
    pub fn build_screenshare_config(
        &self,
        hardware: &UiHardwareCapabilities,
        targets: &[UiCaptureTarget],
    ) -> UiScreenshareConfig {
        let clean = self.sanitized();
        let selectable = hardware.selectable_codecs();
        let codec = match clean.codec {
            Some(c) if hardware.is_codec_selectable(c) || selectable.is_empty() => c,
            _ => {
                if selectable.is_empty() || hardware.is_codec_selectable(UiVideoCodec::H264) {
                    UiVideoCodec::H264
                } else {
                    selectable[0]
                }
            }
        };
        let preferred_backend = clean.encoder_backend.filter(|&backend| {
            hardware
                .available_encoders_for_codec(codec)
                .iter()
                .any(|e| e.backend == backend)
        });
        let selected_capture_target_id =
            clean.resolve_monitor_target_id(targets).map(str::to_owned);

        UiScreenshareConfig {
            codec,
            resolution: clean.resolution,
            fps: clean.fps,
            max_bitrate_bps: clean.effective_bitrate_bps(),
            simulcast: false,
            preferred_backend,
            include_system_audio: clean.include_system_audio,
            selected_capture_target_id,
            selected_audio_target_id: None,
            // Quick-share always uses all desktop audio (excluding Ratrix & EasyEffects).
            audio_filter: UiScreenshareAudioFilter::default(),
            preserve_resolution: false,
            // Capture mode is strictly locked to entire screen (never dual-app).
            dual_share: UiDualShareConfig::default(),
        }
    }
}

/// User-selected screenshare encoder & capture parameters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiScreenshareConfig {
    pub codec: UiVideoCodec,
    pub resolution: UiResolutionPreset,
    pub fps: UiFrameRatePreset,
    pub max_bitrate_bps: u64,
    pub simulcast: bool,
    pub preferred_backend: Option<UiEncoderBackend>,
    pub include_system_audio: bool,
    pub selected_capture_target_id: Option<String>,
    pub selected_audio_target_id: Option<String>,
    pub audio_filter: UiScreenshareAudioFilter,
    pub preserve_resolution: bool,
    pub dual_share: UiDualShareConfig,
}

impl Default for UiScreenshareConfig {
    fn default() -> Self {
        Self {
            codec: UiVideoCodec::H264,
            resolution: UiResolutionPreset::P1080,
            fps: UiFrameRatePreset::Fps30,
            max_bitrate_bps: recommended_bitrate_bps(
                UiResolutionPreset::P1080,
                UiFrameRatePreset::Fps30,
            ),
            simulcast: false,
            preferred_backend: None,
            include_system_audio: true,
            selected_capture_target_id: None,
            selected_audio_target_id: None,
            audio_filter: UiScreenshareAudioFilter::default(),
            preserve_resolution: false,
            dual_share: UiDualShareConfig::default(),
        }
    }
}

/// Active resolved screenshare plan reported back from `RtcActor`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiResolvedScreensharePlan {
    pub config: UiScreenshareConfig,
    pub selected_encoder_backend: UiEncoderBackend,
    pub selected_encoder_name: String,
    pub fallback_reason: Option<String>,
}

/// Lifecycle state of the active MatrixRTC call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum UiCallConnectionState {
    #[default]
    Idle,
    DiscoveringFocus,
    Joining,
    Connected,
    Reconnecting,
    Failed(String),
}

impl UiCallConnectionState {
    #[inline]
    pub const fn is_active(&self) -> bool {
        matches!(
            self,
            Self::DiscoveringFocus | Self::Joining | Self::Connected | Self::Reconnecting
        )
    }

    #[inline]
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Idle => "[CALL: IDLE]",
            Self::DiscoveringFocus => "[CALL: DISCOVERING]",
            Self::Joining => "[CALL: JOINING]",
            Self::Connected => "[CALL: LIVE]",
            Self::Reconnecting => "[CALL: RECONNECTING]",
            Self::Failed(_) => "[CALL: FAILED]",
        }
    }
}

/// Honest end-to-end encryption lock state for the active RTC call.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub enum UiCallE2eeStatus {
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

impl UiCallE2eeStatus {
    #[inline]
    pub const fn tag(&self) -> &'static str {
        match self {
            Self::Unencrypted => "[E2EE: OFF]",
            Self::NegotiatingKeys { .. } => "[E2EE: SYNCING]",
            Self::Locked { .. } => "[E2EE: LOCKED]",
            Self::Error { .. } => "[E2EE: ERROR]",
        }
    }
}

/// Live 1 Hz telemetry snapshot rendered in the monochrome call HUD.
#[derive(Debug, Clone, PartialEq)]
pub struct UiCallTelemetry {
    pub video_codec: Option<UiVideoCodec>,
    pub audio_codec: String,
    pub resolution: Option<(u32, u32)>,
    pub fps: f32,
    pub video_bitrate_kbps: u32,
    pub audio_bitrate_kbps: u32,
    pub rtt_ms: Option<u32>,
    pub packet_loss_pct: f32,
    pub encoder_backend: Option<UiEncoderBackend>,
    pub encoder_implementation: Option<String>,
    pub e2ee_status: UiCallE2eeStatus,
    pub sample_timestamp_ms: u64,
    pub freeze_count_delta: u32,
    pub total_freeze_duration_ms_delta: u32,
    pub bandwidth_limited: bool,
}

impl Default for UiCallTelemetry {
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
            e2ee_status: UiCallE2eeStatus::Unencrypted,
            sample_timestamp_ms: 0,
            freeze_count_delta: 0,
            total_freeze_duration_ms_delta: 0,
            bandwidth_limited: false,
        }
    }
}

impl UiCallTelemetry {
    /// Formats a deterministic tabular monospace telemetry readout for the Call Stage HUD.
    pub fn format_hud_line(&self) -> String {
        let codec_str =
            self.video_codec
                .map(UiVideoCodec::label)
                .unwrap_or(if self.audio_codec.is_empty() {
                    "---"
                } else {
                    "OPUS"
                });
        let res_str = match self.resolution {
            Some((w, h)) => format!("{w}x{h}"),
            None => "---".to_owned(),
        };
        let fps_str = if self.fps > 0.0 {
            format!("{:.0}", self.fps.round())
        } else {
            "--".to_owned()
        };
        let total_kbps = self
            .video_bitrate_kbps
            .saturating_add(self.audio_bitrate_kbps);
        let rtt_str = match self.rtt_ms {
            Some(ms) => format!("{ms}ms"),
            None => "--".to_owned(),
        };
        let backend_str = self.active_encoder_tag();

        format!(
            "CODEC: {codec_str} | RES: {res_str} | FPS: {fps_str} | RATE: {total_kbps} kbps | RTT: {rtt_str} | LOSS: {:.1}% | ENC: {backend_str}",
            self.packet_loss_pct.clamp(0.0, 100.0)
        )
    }

    /// Returns the short monochrome label for the active video/audio encoder backend.
    pub fn active_encoder_tag(&self) -> &'static str {
        if self.video_codec.is_some()
            && (is_software_impl_name(self.encoder_implementation.as_deref())
                || matches!(self.encoder_backend, Some(UiEncoderBackend::Software)))
        {
            "CPU (SW)"
        } else {
            self.encoder_backend
                .map(UiEncoderBackend::short_tag)
                .unwrap_or("OPUS")
        }
    }

    /// Formats a concise one-line telemetry summary for collapsed Call Stage headers.
    pub fn format_compact_summary(&self) -> String {
        let mut parts = Vec::new();
        if let Some((w, h)) = self.resolution {
            if self.fps > 0.0 {
                parts.push(format!("{w}x{h} · {:.0}fps", self.fps.round()));
            } else {
                parts.push(format!("{w}x{h}"));
            }
        } else {
            parts.push("Opus 48kHz".to_owned());
        }
        if let Some(ms) = self.rtt_ms {
            parts.push(format!("{ms}ms"));
        }
        parts.join(" · ")
    }
}

fn is_software_impl_name(impl_name: Option<&str>) -> bool {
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

/// Distinguishes a remote participant's microphone voice track from their screenshare audio track.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiAudioStreamKind {
    Voice,
    ScreenshareAudio,
}

/// Independent per-participant Voice, Stream Audio, and Soundboard mute snapshot.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct UiParticipantAudio {
    pub voice_volume: f32,
    pub voice_muted: bool,
    pub stream_volume: f32,
    pub stream_muted: bool,
    pub soundboard_muted: bool,
}

impl Default for UiParticipantAudio {
    fn default() -> Self {
        Self {
            voice_volume: 1.0,
            voice_muted: false,
            stream_volume: 1.0,
            stream_muted: false,
            soundboard_muted: false,
        }
    }
}

/// Remote participant state rendered in Call Stage & Audio Mixer.
#[derive(Debug, Clone, PartialEq)]
pub struct UiParticipantState {
    pub participant_id: String,
    pub user_id: String,
    pub device_id: String,
    pub display_name: String,
    pub audio: UiParticipantAudio,
    pub is_speaking: bool,
    pub mic_muted_remotely: bool,
    pub has_screenshare_video: bool,
    pub screenshare_video_track_ids: Vec<String>,
    pub screenshare_video_subscribed: bool,
    pub has_screenshare_audio: bool,
    pub screenshare_audio_track_ids: Vec<String>,
    pub screenshare_audio_subscribed: bool,
    pub e2ee_key_installed: bool,
    pub testing_mic: bool,
}

impl UiParticipantState {
    /// Returns the primary published remote screenshare video track SID, if known.
    #[inline]
    pub fn published_video_track_id(&self) -> Option<&str> {
        self.screenshare_video_track_ids.first().map(String::as_str)
    }

    /// Returns `true` when the remote participant has a published screenshare video track that
    /// is currently subscribed/watched locally.
    #[inline]
    pub const fn is_watching_screenshare_video(&self) -> bool {
        self.has_screenshare_video && self.screenshare_video_subscribed
    }

    #[inline]
    pub const fn is_watching_screenshare(&self) -> bool {
        self.is_watching_screenshare_video()
    }

    #[inline]
    pub const fn voice_gain(&self) -> f32 {
        self.audio.voice_volume
    }

    #[inline]
    pub const fn voice_locally_muted(&self) -> bool {
        self.audio.voice_muted
    }

    #[inline]
    pub const fn screenshare_audio_gain(&self) -> f32 {
        self.audio.stream_volume
    }

    #[inline]
    pub const fn screenshare_audio_locally_muted(&self) -> bool {
        self.audio.stream_muted
    }

    #[inline]
    pub const fn stream_gain(&self, stream: UiAudioStreamKind) -> f32 {
        match stream {
            UiAudioStreamKind::Voice => self.audio.voice_volume,
            UiAudioStreamKind::ScreenshareAudio => self.audio.stream_volume,
        }
    }

    #[inline]
    pub const fn is_stream_locally_muted(&self, stream: UiAudioStreamKind) -> bool {
        match stream {
            UiAudioStreamKind::Voice => self.audio.voice_muted,
            UiAudioStreamKind::ScreenshareAudio => self.audio.stream_muted,
        }
    }

    #[inline]
    pub fn has_custom_audio_override(&self) -> bool {
        self.audio.voice_muted
            || self.audio.stream_muted
            || (self.audio.voice_volume - 1.0).abs() >= 1e-4
            || (self.audio.stream_volume - 1.0).abs() >= 1e-4
    }
}

/// Default local soundboard master output volume scalar (`0.0..=1.0`).
pub const DEFAULT_UI_SOUNDBOARD_VOLUME: f32 = 0.8;
pub const DEFAULT_UI_CUE_SOUNDS_VOLUME: f32 = 0.8;

/// Preview action for Settings → Audio `[TEST]` call/UI cue buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiCallCuePreview {
    JoinLeave,
    MuteUnmute,
    Ringtone,
}

/// Pending confirmation payload when joining a call already active on another own device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiCallTakeoverPrompt {
    pub room_id: String,
    pub other_device_ids: Vec<String>,
    pub message: String,
}

/// Complete UI-facing RTC & hardware state snapshot mirrored from `rtc_host`.
#[derive(Debug, Clone, PartialEq)]
pub struct UiRtcState {
    pub connection: UiCallConnectionState,
    pub active_room_id: Option<String>,
    pub local_participant_id: Option<String>,
    pub mic_muted: bool,
    pub mic_force_muted_by_room: bool,
    pub deafened: bool,
    pub call_join_blocked_rooms: BTreeSet<String>,
    pub voice_profile: UiVoiceProfile,
    pub voice_input_mode: UiVoiceInputMode,
    pub last_vad_threshold_dbfs: f32,
    pub last_vad_holdover_ms: u32,
    pub last_vad_auto_sensitivity: bool,
    pub ptt_pressed: bool,
    pub ptt_config: UiPttConfig,
    pub active_screenshare: Option<UiResolvedScreensharePlan>,
    pub local_screenshare_audio_active: bool,
    pub local_testing_mic: bool,
    pub mic_test_loopback: bool,
    pub participants: BTreeMap<String, UiParticipantState>,
    /// Bounded map of remote `user_id -> disconnected_at_ms` recorded when LiveKit emits
    /// `ParticipantDisconnected` during the active room's call, suppressing stale signaling-only
    /// `call.member` entries whose `created_ts_ms <= disconnected_at_ms`.
    pub remote_departed_at_ms: BTreeMap<String, u64>,
    pub telemetry: UiCallTelemetry,
    pub hardware: UiHardwareCapabilities,
    pub graphics_prefs: UiGraphicsPrefs,
    pub selected_audio_input: Option<String>,
    pub selected_audio_output: Option<String>,
    pub noise_suppression_enabled: bool,
    pub auto_watch_screenshares: bool,
    pub mic_input_gain: f32,
    pub capture_targets: Vec<UiCaptureTarget>,
    pub audio_targets: Vec<UiAppAudioTarget>,
    pub audio_apps: Vec<UiAudioAppEntry>,
    pub screenshare_audio_filter: UiScreenshareAudioFilter,
    pub quick_share: QuickShareDefaults,
    pub soundboard_master_volume: f32,
    pub soundboard_muted_users: BTreeSet<String>,
    pub cue_sounds_volume: f32,
    pub cue_join_leave_enabled: bool,
    pub cue_mute_deafen_enabled: bool,
    pub cue_ringtone_enabled: bool,
    pub call_notice: Option<String>,
    pub pending_takeover_prompt: Option<UiCallTakeoverPrompt>,
    pub mic_unavailable_warning: Option<String>,
    pub global_hotkeys_status: crate::keybindings::GlobalHotkeysStatus,
    pub last_error: Option<String>,
}

impl Default for UiRtcState {
    fn default() -> Self {
        Self {
            connection: UiCallConnectionState::default(),
            active_room_id: None,
            local_participant_id: None,
            mic_muted: false,
            mic_force_muted_by_room: false,
            deafened: false,
            call_join_blocked_rooms: BTreeSet::new(),
            voice_profile: UiVoiceProfile::default(),
            voice_input_mode: UiVoiceInputMode::default(),
            last_vad_threshold_dbfs: -42.0,
            last_vad_holdover_ms: 250,
            last_vad_auto_sensitivity: true,
            ptt_pressed: false,
            ptt_config: UiPttConfig::default(),
            active_screenshare: None,
            local_screenshare_audio_active: false,
            local_testing_mic: false,
            mic_test_loopback: false,
            participants: BTreeMap::new(),
            remote_departed_at_ms: BTreeMap::new(),
            telemetry: UiCallTelemetry::default(),
            hardware: UiHardwareCapabilities::default(),
            graphics_prefs: UiGraphicsPrefs::default(),
            selected_audio_input: None,
            selected_audio_output: None,
            noise_suppression_enabled: true,
            auto_watch_screenshares: true,
            mic_input_gain: 1.0,
            capture_targets: Vec::new(),
            audio_targets: Vec::new(),
            audio_apps: Vec::new(),
            screenshare_audio_filter: UiScreenshareAudioFilter::default(),
            quick_share: QuickShareDefaults::default(),
            soundboard_master_volume: DEFAULT_UI_SOUNDBOARD_VOLUME,
            soundboard_muted_users: BTreeSet::new(),
            cue_sounds_volume: DEFAULT_UI_CUE_SOUNDS_VOLUME,
            cue_join_leave_enabled: true,
            cue_mute_deafen_enabled: true,
            cue_ringtone_enabled: true,
            call_notice: None,
            pending_takeover_prompt: None,
            mic_unavailable_warning: None,
            global_hotkeys_status: crate::keybindings::GlobalHotkeysStatus::Inactive,
            last_error: None,
        }
    }
}

/// Pixel memory layout transferred across the zero-Tokio `VideoViewport` mailbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiPixelFormat {
    Nv12,
    I420,
    Bgra,
}

impl UiPixelFormat {
    #[inline]
    pub const fn plane_count(self) -> usize {
        match self {
            Self::Nv12 => 2,
            Self::I420 => 3,
            Self::Bgra => 1,
        }
    }

    #[inline]
    pub const fn requires_even_dimensions(self) -> bool {
        matches!(self, Self::Nv12 | Self::I420)
    }
}

/// Optional callback receiving a [`UiVideoFrame`]'s backing buffer once dropped.
pub type UiVideoBufferRecycler = Arc<dyn Fn(Vec<u8>) + Send + Sync>;

/// Validated raw video frame transferred from `rtc_host` to `VideoViewport` with zero Tokio types.
pub struct UiVideoFrame {
    format: UiPixelFormat,
    width: u32,
    height: u32,
    strides: [u32; 3],
    plane_offsets: [usize; 3],
    plane_sizes: [usize; 3],
    data: Vec<u8>,
    timestamp_us: u64,
    recycler: Option<UiVideoBufferRecycler>,
}

impl std::fmt::Debug for UiVideoFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UiVideoFrame")
            .field("format", &self.format)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("strides", &self.strides)
            .field("plane_offsets", &self.plane_offsets)
            .field("plane_sizes", &self.plane_sizes)
            .field("data", &self.data)
            .field("timestamp_us", &self.timestamp_us)
            .finish()
    }
}

impl Clone for UiVideoFrame {
    fn clone(&self) -> Self {
        Self {
            format: self.format,
            width: self.width,
            height: self.height,
            strides: self.strides,
            plane_offsets: self.plane_offsets,
            plane_sizes: self.plane_sizes,
            data: self.data.clone(),
            timestamp_us: self.timestamp_us,
            recycler: None,
        }
    }
}

impl PartialEq for UiVideoFrame {
    fn eq(&self, other: &Self) -> bool {
        self.format == other.format
            && self.width == other.width
            && self.height == other.height
            && self.strides == other.strides
            && self.plane_offsets == other.plane_offsets
            && self.plane_sizes == other.plane_sizes
            && self.data == other.data
            && self.timestamp_us == other.timestamp_us
    }
}

impl Eq for UiVideoFrame {}

impl Drop for UiVideoFrame {
    fn drop(&mut self) {
        if let Some(recycler) = self.recycler.take() {
            let data = std::mem::take(&mut self.data);
            if !data.is_empty() {
                recycler(data);
            }
        }
    }
}

impl UiVideoFrame {
    /// Constructs and validates plane bounds/strides for `NV12`, `I420`, or `BGRA`.
    pub fn new(
        format: UiPixelFormat,
        width: u32,
        height: u32,
        strides: [u32; 3],
        data: Vec<u8>,
        timestamp_us: u64,
    ) -> Result<Self, String> {
        Self::new_with_recycler(format, width, height, strides, data, timestamp_us, None)
    }

    /// Constructs and validates a frame whose backing buffer is returned to `recycler` on drop.
    pub fn new_with_recycler(
        format: UiPixelFormat,
        width: u32,
        height: u32,
        strides: [u32; 3],
        data: Vec<u8>,
        timestamp_us: u64,
        recycler: Option<UiVideoBufferRecycler>,
    ) -> Result<Self, String> {
        let return_buf = |data: Vec<u8>, recycler: Option<UiVideoBufferRecycler>| {
            if let Some(r) = recycler {
                if !data.is_empty() {
                    r(data);
                }
            }
        };

        if width == 0 || height == 0 {
            return_buf(data, recycler);
            return Err(format!("invalid zero frame dimensions {width}x{height}"));
        }
        if width > MAX_UI_VIDEO_DIM || height > MAX_UI_VIDEO_DIM {
            return_buf(data, recycler);
            return Err(format!(
                "frame dimensions {width}x{height} exceed {MAX_UI_VIDEO_DIM}"
            ));
        }
        if format.requires_even_dimensions()
            && (!width.is_multiple_of(2) || !height.is_multiple_of(2))
        {
            return_buf(data, recycler);
            return Err(format!(
                "subsampled YUV frame requires even dimensions, got {width}x{height}"
            ));
        }

        let plane_count = format.plane_count();
        let mut plane_offsets = [0usize; 3];
        let mut plane_sizes = [0usize; 3];
        let mut cursor = 0usize;

        for (plane, &stride) in strides.iter().enumerate() {
            if plane >= plane_count {
                continue;
            }
            let min_stride = match (format, plane) {
                (UiPixelFormat::Bgra, 0) => match width.checked_mul(4) {
                    Some(v) => v,
                    None => {
                        return_buf(data, recycler);
                        return Err("stride overflow".to_owned());
                    }
                },
                (UiPixelFormat::Nv12, 0 | 1) => width,
                (UiPixelFormat::I420, 0) => width,
                (UiPixelFormat::I420, 1 | 2) => width / 2,
                _ => {
                    return_buf(data, recycler);
                    return Err("invalid plane index".to_owned());
                }
            };
            if stride < min_stride {
                return_buf(data, recycler);
                return Err(format!(
                    "plane {plane} stride {stride} smaller than minimum {min_stride}"
                ));
            }
            let rows = match (format, plane) {
                (UiPixelFormat::Bgra, 0) => height,
                (UiPixelFormat::Nv12, 0) => height,
                (UiPixelFormat::Nv12, 1) => height / 2,
                (UiPixelFormat::I420, 0) => height,
                (UiPixelFormat::I420, 1 | 2) => height / 2,
                _ => {
                    return_buf(data, recycler);
                    return Err("invalid plane index".to_owned());
                }
            };
            let bytes = match (stride as usize).checked_mul(rows as usize) {
                Some(v) => v,
                None => {
                    return_buf(data, recycler);
                    return Err("plane byte size overflow".to_owned());
                }
            };
            plane_offsets[plane] = cursor;
            plane_sizes[plane] = bytes;
            cursor = match cursor.checked_add(bytes) {
                Some(v) => v,
                None => {
                    return_buf(data, recycler);
                    return Err("total frame byte size overflow".to_owned());
                }
            };
        }

        if data.len() < cursor {
            let actual = data.len();
            return_buf(data, recycler);
            return Err(format!(
                "frame buffer too small: need {cursor} bytes, got {actual}"
            ));
        }

        Ok(Self {
            format,
            width,
            height,
            strides,
            plane_offsets,
            plane_sizes,
            data,
            timestamp_us,
            recycler,
        })
    }

    #[inline]
    pub const fn format(&self) -> UiPixelFormat {
        self.format
    }

    #[inline]
    pub const fn width(&self) -> u32 {
        self.width
    }

    #[inline]
    pub const fn height(&self) -> u32 {
        self.height
    }

    #[inline]
    pub const fn strides(&self) -> [u32; 3] {
        self.strides
    }

    #[inline]
    pub const fn stride(&self, plane: usize) -> u32 {
        if plane < 3 {
            self.strides[plane]
        } else {
            0
        }
    }

    #[inline]
    pub const fn timestamp_us(&self) -> u64 {
        self.timestamp_us
    }

    #[inline]
    pub fn plane(&self, index: usize) -> Option<&[u8]> {
        if index >= self.format.plane_count() {
            return None;
        }
        let start = self.plane_offsets[index];
        let end = start.checked_add(self.plane_sizes[index])?;
        self.data.get(start..end)
    }
}

struct VideoSlotState {
    latest: Option<UiVideoFrame>,
    closed: bool,
    dropped_total: u64,
}

/// Zero-Tokio 1-slot drop-oldest producer handle for pushing decoded video frames to GPUI.
#[derive(Clone)]
pub struct UiVideoFrameSender {
    state: Arc<Mutex<VideoSlotState>>,
    notify_tx: flume::Sender<()>,
}

/// Zero-Tokio 1-slot drop-oldest consumer handle awaited directly on GPUI's `background_executor()`.
#[derive(Clone)]
pub struct UiVideoFrameReceiver {
    state: Arc<Mutex<VideoSlotState>>,
    notify_rx: flume::Receiver<()>,
}

/// Creates a bounded 1-slot latest-frame video mailbox without any Tokio dependency.
pub fn create_ui_video_slot() -> (UiVideoFrameSender, UiVideoFrameReceiver) {
    let state = Arc::new(Mutex::new(VideoSlotState {
        latest: None,
        closed: false,
        dropped_total: 0,
    }));
    let (notify_tx, notify_rx) = flume::bounded(1);
    (
        UiVideoFrameSender {
            state: Arc::clone(&state),
            notify_tx,
        },
        UiVideoFrameReceiver { state, notify_rx },
    )
}

/// Error returned when sending to a closed [`UiVideoFrameSender`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UiVideoSlotClosed;

impl std::fmt::Display for UiVideoSlotClosed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("video frame slot closed")
    }
}

impl std::error::Error for UiVideoSlotClosed {}

impl UiVideoFrameSender {
    /// Stores `frame` in the latest-frame slot (overwriting any unread stale frame) and wakes GPUI.
    ///
    /// Returns `Ok(true)` if an older unread frame was overwritten, `Ok(false)` if slot was empty,
    /// or `Err(UiVideoSlotClosed)` if the slot was closed.
    pub fn send_latest(&self, frame: UiVideoFrame) -> Result<bool, UiVideoSlotClosed> {
        let replaced = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if guard.closed {
                return Err(UiVideoSlotClosed);
            }
            let was_occupied = guard.latest.is_some();
            if was_occupied {
                guard.dropped_total = guard.dropped_total.saturating_add(1);
            }
            guard.latest = Some(frame);
            was_occupied
        };
        let _ = self.notify_tx.try_send(());
        Ok(replaced)
    }

    /// Drops any unread frame currently buffered in the 1-slot mailbox without closing the slot.
    pub fn clear_pending(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.latest = None;
    }

    /// Marks the stream closed and wakes any awaiting receiver.
    pub fn close(&self) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.closed = true;
        guard.latest = None;
        let _ = self.notify_tx.try_send(());
    }
}

impl UiVideoFrameReceiver {
    /// Takes the latest queued frame if available without blocking.
    pub fn take_latest(&self) -> Option<UiVideoFrame> {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.latest.take()
    }

    /// Asynchronously waits for the next latest video frame (compatible with GPUI `background_executor`).
    pub async fn recv_latest_async(&self) -> Option<UiVideoFrame> {
        loop {
            let is_closed = {
                let mut guard = self
                    .state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(frame) = guard.latest.take() {
                    return Some(frame);
                }
                guard.closed
            };
            if is_closed {
                return None;
            }
            if self.notify_rx.recv_async().await.is_err() {
                return self.take_latest();
            }
        }
    }

    pub fn dropped_total(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .dropped_total
    }
}

/// Commands sent non-blockingly from `ratrix-ui` to `crates/ratrix/src/rtc_host/mod.rs`.
#[derive(Debug, Clone, PartialEq)]
pub enum RtcViewCommand {
    JoinCall {
        room_id: String,
    },
    ForceJoinCall {
        room_id: String,
    },
    CancelTakeoverPrompt,
    DismissCallNotice,
    LeaveCall,
    SetMicMuted(bool),
    SetDeafened(bool),
    SetVoiceProfile(UiVoiceProfile),
    SetVoiceInputMode(UiVoiceInputMode),
    SetPttShortcut(String),
    SetPttPressed(bool),
    SetKeybindings(crate::keybindings::KeybindingsConfig),
    /// Dispatches an in-app call keybinding through `rtc_host` so cross-source deduplication
    /// against active OS global hotkeys is enforced at the single authoritative convergence point.
    TriggerKeybindAction(crate::keybindings::KeybindAction),
    /// Opens the Wayland compositor's `org.freedesktop.portal.GlobalShortcuts` configuration dialog.
    ConfigureGlobalHotkeysInPortal,
    SetIdleMicTest(bool),
    SetMicMeterStreaming(bool),
    /// Toggles local "Hear Yourself" echo-excluded playback during Settings mic testing (default OFF).
    SetMicTestLoopback(bool),
    SetAudioInputDevice(Option<String>),
    SetAudioOutputDevice(Option<String>),
    SetNoiseSuppressionEnabled(bool),
    SetAutoWatchScreenshares(bool),
    SetMicInputGain(f32),
    SetCueSoundsVolume(f32),
    SetCueJoinLeaveEnabled(bool),
    SetCueMuteDeafenEnabled(bool),
    SetCueRingtoneEnabled(bool),
    PreviewCallCue(UiCallCuePreview),
    RefreshAudioDevices,
    ResetAudioDefaults,
    RefreshCaptureTargets,
    /// Lazily enumerates active audio-producing desktop apps without probing screen targets.
    RefreshAudioApps,
    /// Asks the host to run its deferred `libwebrtc` runtime encoder probe now (cached; no-op
    /// once resolved) because a view listing encoder capabilities was opened (P01 T1-1).
    ProbeRuntimeEncoders,
    StartScreenshare(UiScreenshareConfig),
    /// Opt-in perf automation screenshare using an animated synthetic BGRA producer
    /// (never exposed in normal UI; only dispatched by `RATRIX_PERF_CONTROL_FILE`).
    StartSyntheticScreenshare {
        config: UiScreenshareConfig,
        width: u32,
        height: u32,
        fps: u32,
    },
    UpdateScreenshare(UiScreenshareConfig),
    StopScreenshare,
    SetScreenshareAudioEnabled {
        enabled: bool,
    },
    /// Updates the per-app screenshare audio filter (`ExcludeApps` / `IncludeApps`) live mid-stream
    /// (and persists it for future shares) without restarting video capture or encoding.
    UpdateScreenshareAudioFilter(UiScreenshareAudioFilter),
    /// Updates the live Dual-App compositor layout without restarting capture or encoding.
    UpdateDualShareLayout(UiDualShareLayout),
    /// Swaps Dual-App Slot A <-> Slot B live without restarting capture or encoding.
    SwapDualShareSlots,
    /// Switches Dual-App focus mode (`Composite`, `SoloA`, `SoloB`) live without restarting capture.
    SetDualShareSolo(UiDualShareFocusMode),
    /// Replaces a single Dual-App capture slot (`SlotA` or `SlotB`) live mid-stream.
    ReplaceDualShareSlot {
        slot: UiDualShareSlot,
        target_id: Option<String>,
        label: Option<String>,
    },
    SetLocalScreensharePreviewEnabled(bool),
    /// Pauses or resumes ONLY remote screenshare video subscriptions while hidden in the tray.
    SetTrayVideoPaused(bool),
    /// Trims host-side caches and requests OS heap reclamation on close-to-tray.
    TrimForTray,
    SetRemoteScreenshareWatching {
        participant_id: String,
        video_track_id: String,
        subscribed: bool,
    },
    UpdateRemoteVideoViewport {
        participant_id: String,
        track_id: String,
        visible: bool,
        width: u32,
        height: u32,
    },
    SetParticipantVoiceVolume {
        participant_id: String,
        volume: f32,
    },
    SetParticipantVoiceMuted {
        participant_id: String,
        muted: bool,
    },
    SetParticipantStreamVolume {
        participant_id: String,
        volume: f32,
    },
    SetParticipantStreamMuted {
        participant_id: String,
        muted: bool,
    },
    SetParticipantAudioGain {
        participant_id: String,
        stream: UiAudioStreamKind,
        gain: f32,
    },
    SetParticipantAudioMuted {
        participant_id: String,
        stream: UiAudioStreamKind,
        muted: bool,
    },
    ResetParticipantVolumes {
        participant_id: String,
    },
    PlaySoundboardClip {
        url: String,
        shortcode: String,
    },
    SetSoundboardMasterVolume(f32),
    SetParticipantSoundboardMuted {
        user_id: String,
        muted: bool,
    },
    StopAllSoundboard,
    SaveGraphicsPreferences {
        ui_gpu_id: Option<String>,
        ui_gpu_device_id: Option<u32>,
        default_encoder: Option<UiEncoderBackend>,
        mark_prompt_completed: bool,
    },
    /// Persists Quick-Share keybind defaults (`resolution`, `fps`, `bitrate_kbps`, audio, codec/encoder, default monitor).
    SaveQuickShareDefaults(QuickShareDefaults),
    /// Opens a one-shot monitor-only XDG ScreenCast portal picker on Wayland to capture and save
    /// a `persist_mode = 2` restore token for zero-prompt Quick-Share keybind launches.
    PickWaylandQuickShareDisplay,
    /// Clears the saved Wayland Quick-Share portal restore token.
    ClearWaylandQuickShareToken,
    DismissError,
    Shutdown,
}

impl RtcViewCommand {
    /// Constructs a per-stream volume command for Pass 7H sliders.
    #[inline]
    pub fn set_participant_stream_volume(
        participant_id: impl Into<String>,
        stream: UiAudioStreamKind,
        gain: f32,
    ) -> Self {
        Self::SetParticipantAudioGain {
            participant_id: participant_id.into(),
            stream,
            gain,
        }
    }

    /// Constructs a per-stream local-mute command for Pass 7H toggles.
    #[inline]
    pub fn set_participant_stream_muted(
        participant_id: impl Into<String>,
        stream: UiAudioStreamKind,
        muted: bool,
    ) -> Self {
        Self::SetParticipantAudioMuted {
            participant_id: participant_id.into(),
            stream,
            muted,
        }
    }
}

/// Direction of a local host audio device change notification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UiAudioDeviceDirection {
    Input,
    Output,
}

impl UiAudioDeviceDirection {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Input => "Microphone",
            Self::Output => "Output",
        }
    }

    #[inline]
    pub const fn lower_label(self) -> &'static str {
        match self {
            Self::Input => "microphone",
            Self::Output => "output",
        }
    }
}

/// Interactive bottom-right audio device / default / driver change notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAudioDeviceNotice {
    /// Following `System Default`: already rebound immediately to `new_device`.
    AutoSwitched {
        direction: UiAudioDeviceDirection,
        new_device: String,
        previous_device: Option<String>,
    },
    /// Specific device is pinned and still healthy while the OS default changed.
    DefaultChangedPrompt {
        direction: UiAudioDeviceDirection,
        new_device: String,
    },
    /// Pinned device disappeared or errored; already fell back to `fallback_device`.
    Fallback {
        direction: UiAudioDeviceDirection,
        fallback_device: String,
        missing_device: String,
    },
    /// Previously missing pinned device reappeared.
    PinnedReturned {
        direction: UiAudioDeviceDirection,
        device_name: String,
    },
}

/// Events emitted from `crates/ratrix/src/rtc_host/mod.rs` back into GPUI's foreground coordinator.
pub enum RtcViewEvent {
    StateChanged(Arc<UiRtcState>),
    TelemetryTick(UiCallTelemetry),
    MicLevelUpdated(UiMicMeter),
    RemoteVideoTrackAttached {
        participant_id: String,
        track_id: String,
        frames: UiVideoFrameReceiver,
    },
    RemoteVideoTrackDetached {
        participant_id: String,
        track_id: String,
    },
    LocalScreensharePreviewAttached {
        frames: UiVideoFrameReceiver,
    },
    LocalScreensharePreviewDetached,
    SoundboardPlaybackStarted {
        shortcode: String,
        sender_user_id: String,
        duration_ms: u64,
        is_local: bool,
    },
    CallNotice {
        room_id: String,
        message: String,
    },
    AudioDeviceNotice(UiAudioDeviceNotice),
    /// Emitted when an OS-level background global hotkey fires so GPUI can record focus
    /// deduplication and handle UI-dependent actions (such as opening the screenshare picker).
    GlobalHotkeyTriggered {
        action: crate::keybindings::KeybindAction,
    },
    ErrorOccurred {
        scope: String,
        message: String,
    },
}

/// Foreground GPUI handle for dispatching [`RtcViewCommand`]s and receiving [`RtcViewEvent`]s.
#[derive(Clone)]
pub struct RtcViewBridge {
    pub cmd_tx: flume::Sender<RtcViewCommand>,
    pub evt_rx: flume::Receiver<RtcViewEvent>,
}

impl RtcViewBridge {
    /// Non-blocking dispatch suitable for GPUI button, slider, and modal callbacks.
    pub fn send(&self, cmd: RtcViewCommand) {
        if let Err(err) = self.cmd_tx.try_send(cmd) {
            tracing::debug!(?err, "Dropped RtcViewCommand (channel full or closed)");
        }
    }

    /// Creates a disconnected no-op bridge for standalone tests and layout previews.
    pub fn noop() -> Self {
        let (bridge, _endpoints) = create_rtc_view_bridge();
        bridge
    }
}

/// Background worker endpoints consumed by `crates/ratrix/src/rtc_host/mod.rs`.
pub struct RtcViewWorkerEndpoints {
    pub cmd_rx: flume::Receiver<RtcViewCommand>,
    pub evt_tx: flume::Sender<RtcViewEvent>,
}

/// Creates a bounded [`RtcViewBridge`] / [`RtcViewWorkerEndpoints`] pair.
pub fn create_rtc_view_bridge() -> (RtcViewBridge, RtcViewWorkerEndpoints) {
    let (cmd_tx, cmd_rx) = flume::bounded(RTC_VIEW_CMD_CAPACITY);
    let (evt_tx, evt_rx) = flume::bounded(RTC_VIEW_EVT_CAPACITY);
    (
        RtcViewBridge { cmd_tx, evt_rx },
        RtcViewWorkerEndpoints { cmd_rx, evt_tx },
    )
}

/// Conditional First-Launch Dual-GPU Modal rule (`SPEC.md` §4.3):
/// shown ONLY when BOTH an iGPU and dGPU were detected AND no preference has been saved yet.
#[inline]
pub fn should_show_dual_gpu_modal(
    hardware: &UiHardwareCapabilities,
    prefs: &UiGraphicsPrefs,
) -> bool {
    hardware.should_prompt_gpu_selection
        && !prefs.gpu_prompt_completed
        && prefs.selected_ui_gpu_id.is_none()
}

/// Recommended starting bitrate in bps for a `(UiResolutionPreset, UiFrameRatePreset)` pair.
#[inline]
pub const fn recommended_bitrate_bps(
    resolution: UiResolutionPreset,
    fps: UiFrameRatePreset,
) -> u64 {
    match (resolution, fps) {
        (UiResolutionPreset::P720, UiFrameRatePreset::Fps15) => 1_200_000,
        (UiResolutionPreset::P720, UiFrameRatePreset::Fps30) => 2_200_000,
        (UiResolutionPreset::P720, UiFrameRatePreset::Fps60) => 3_500_000,
        (UiResolutionPreset::P1080, UiFrameRatePreset::Fps15) => 2_500_000,
        (UiResolutionPreset::P1080, UiFrameRatePreset::Fps30) => 4_500_000,
        (UiResolutionPreset::P1080, UiFrameRatePreset::Fps60) => 6_500_000,
        (UiResolutionPreset::P1440, UiFrameRatePreset::Fps15) => 4_000_000,
        (UiResolutionPreset::P1440, UiFrameRatePreset::Fps30) => 7_000_000,
        (UiResolutionPreset::P1440, UiFrameRatePreset::Fps60) => 10_000_000,
        (UiResolutionPreset::Native, UiFrameRatePreset::Fps15) => 5_000_000,
        (UiResolutionPreset::Native, UiFrameRatePreset::Fps30) => 8_000_000,
        (UiResolutionPreset::Native, UiFrameRatePreset::Fps60) => 12_000_000,
    }
}

/// Parses a user-entered bitrate string (e.g. `"6000"` kbps or `"6.5M"` / `"6500 kbps"`) into bps.
pub fn parse_bitrate_input_bps(raw: &str) -> Result<u64, String> {
    let trimmed = raw.trim().to_ascii_lowercase();
    if trimmed.is_empty() {
        return Err("Enter a bitrate between 250 kbps and 25000 kbps.".to_owned());
    }

    let bps = if let Some(num_str) = trimmed
        .strip_suffix("mbps")
        .or_else(|| trimmed.strip_suffix('m'))
    {
        let mbps: f64 = num_str
            .trim()
            .parse()
            .map_err(|_| "Invalid Mbps bitrate number.".to_owned())?;
        if !mbps.is_finite() || mbps <= 0.0 {
            return Err("Bitrate must be positive.".to_owned());
        }
        (mbps * 1_000_000.0).round() as u64
    } else {
        let num_str = trimmed
            .strip_suffix("kbps")
            .or_else(|| trimmed.strip_suffix('k'))
            .unwrap_or(&trimmed)
            .trim();
        let kbps: f64 = num_str
            .parse()
            .map_err(|_| "Invalid kbps bitrate number.".to_owned())?;
        if !kbps.is_finite() || kbps <= 0.0 {
            return Err("Bitrate must be positive.".to_owned());
        }
        (kbps * 1_000.0).round() as u64
    };

    if !(MIN_BITRATE_BPS..=MAX_BITRATE_BPS).contains(&bps) {
        return Err(format!(
            "Bitrate must be between {} kbps and {} kbps.",
            MIN_BITRATE_BPS / 1_000,
            MAX_BITRATE_BPS / 1_000
        ));
    }
    Ok(bps)
}

/// Normalizes a dBFS reading (`UI_METER_FLOOR_DBFS..=0.0`) into `0.0..=1.0`.
#[inline]
pub fn dbfs_to_meter_fraction(dbfs: f32) -> f32 {
    if !dbfs.is_finite() {
        return 0.0;
    }
    ((dbfs - UI_METER_FLOOR_DBFS) / (0.0 - UI_METER_FLOOR_DBFS)).clamp(0.0, 1.0)
}

/// Maps a normalized `0.0..=1.0` meter fraction back to dBFS (`UI_METER_FLOOR_DBFS..=0.0`).
#[inline]
pub fn meter_fraction_to_dbfs(fraction: f32) -> f32 {
    let clamped = if fraction.is_finite() {
        fraction.clamp(0.0, 1.0)
    } else {
        0.0
    };
    UI_METER_FLOOR_DBFS + clamped * (0.0 - UI_METER_FLOOR_DBFS)
}

/// Formats a `0.0..=2.0` participant volume scalar as `"0%"`..`"200%"`.
#[inline]
pub fn format_volume_percent(volume: f32) -> String {
    let clamped = if volume.is_finite() {
        volume.clamp(MIN_PARTICIPANT_VOL, MAX_PARTICIPANT_VOL)
    } else {
        1.0
    };
    format!("{:.0}%", (clamped * 100.0).round())
}

/// Formats a `0.0..=1.0` soundboard master volume scalar as `"0%"`..`"100%"`.
#[inline]
pub fn format_soundboard_volume_percent(volume: f32) -> String {
    let clamped = if volume.is_finite() {
        volume.clamp(0.0, 1.0)
    } else {
        DEFAULT_UI_SOUNDBOARD_VOLUME
    };
    format!("{:.0}%", (clamped * 100.0).round())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_gpu(id: &str, class: UiGpuClass, vendor: UiGpuVendor, dev_id: u32) -> UiGpuInfo {
        UiGpuInfo {
            id: id.to_owned(),
            name: format!("{id} GPU"),
            vendor,
            vendor_id: 0x8086,
            device_id: dev_id,
            class,
            dedicated_vram_mb: None,
            driver_name: None,
            tradeoff_description: class.tradeoff_description().to_owned(),
        }
    }

    #[test]
    fn dual_gpu_modal_trigger_matrix() {
        let single_gpu = UiHardwareCapabilities {
            gpus: vec![sample_gpu(
                "igpu",
                UiGpuClass::Integrated,
                UiGpuVendor::Intel,
                1,
            )],
            encoders: vec![],
            should_prompt_gpu_selection: false,
            recommended_ui_gpu_id: Some("igpu".to_owned()),
            ..Default::default()
        };
        let dual_gpu = UiHardwareCapabilities {
            gpus: vec![
                sample_gpu("igpu", UiGpuClass::Integrated, UiGpuVendor::Intel, 1),
                sample_gpu("dgpu", UiGpuClass::Discrete, UiGpuVendor::Nvidia, 2),
            ],
            encoders: vec![],
            should_prompt_gpu_selection: true,
            recommended_ui_gpu_id: Some("igpu".to_owned()),
            ..Default::default()
        };

        let fresh_prefs = UiGraphicsPrefs::default();
        assert!(!should_show_dual_gpu_modal(&single_gpu, &fresh_prefs));
        assert!(should_show_dual_gpu_modal(&dual_gpu, &fresh_prefs));

        let completed_prefs = UiGraphicsPrefs {
            gpu_prompt_completed: true,
            ..Default::default()
        };
        assert!(!should_show_dual_gpu_modal(&dual_gpu, &completed_prefs));

        let saved_gpu_prefs = UiGraphicsPrefs {
            selected_ui_gpu_id: Some("igpu".to_owned()),
            ..Default::default()
        };
        assert!(!should_show_dual_gpu_modal(&dual_gpu, &saved_gpu_prefs));
    }

    #[test]
    fn bitrate_input_parsing_and_bounds() {
        assert_eq!(parse_bitrate_input_bps("6000").unwrap(), 6_000_000);
        assert_eq!(parse_bitrate_input_bps("6500 kbps").unwrap(), 6_500_000);
        assert_eq!(parse_bitrate_input_bps("6.5M").unwrap(), 6_500_000);
        assert_eq!(parse_bitrate_input_bps("25 mbps").unwrap(), 25_000_000);
        assert_eq!(parse_bitrate_input_bps("250").unwrap(), 250_000);

        assert!(parse_bitrate_input_bps("").is_err());
        assert!(parse_bitrate_input_bps("100").is_err());
        assert!(parse_bitrate_input_bps("30000").is_err());
        assert!(parse_bitrate_input_bps("abc").is_err());
    }

    #[test]
    fn dbfs_normalization_and_volume_formatting() {
        assert_eq!(dbfs_to_meter_fraction(-80.0), 0.0);
        assert_eq!(dbfs_to_meter_fraction(-120.0), 0.0);
        assert_eq!(dbfs_to_meter_fraction(0.0), 1.0);
        assert!((dbfs_to_meter_fraction(-40.0) - 0.5).abs() < 0.001);
        assert!((meter_fraction_to_dbfs(0.5) - (-40.0)).abs() < 0.001);

        assert_eq!(format_volume_percent(0.0), "0%");
        assert_eq!(format_volume_percent(1.0), "100%");
        assert_eq!(format_volume_percent(2.0), "200%");
        assert_eq!(format_volume_percent(5.0), "200%");

        assert_eq!(format_soundboard_volume_percent(0.0), "0%");
        assert_eq!(format_soundboard_volume_percent(0.8), "80%");
        assert_eq!(format_soundboard_volume_percent(1.5), "100%");
        assert_eq!(format_soundboard_volume_percent(f32::NAN), "80%");
    }

    #[test]
    fn ui_video_frame_validation_and_slot_coalescing() {
        assert!(
            UiVideoFrame::new(UiPixelFormat::Nv12, 63, 32, [64, 64, 0], vec![0; 4096], 0).is_err()
        );
        assert!(UiVideoFrame::new(UiPixelFormat::Bgra, 0, 10, [0, 0, 0], vec![], 0).is_err());
        assert!(
            UiVideoFrame::new(UiPixelFormat::I420, 64, 32, [64, 30, 32], vec![0; 4096], 0).is_err()
        );

        let f1 =
            UiVideoFrame::new(UiPixelFormat::Bgra, 4, 4, [16, 0, 0], vec![1; 64], 100).unwrap();
        let f2 =
            UiVideoFrame::new(UiPixelFormat::Bgra, 4, 4, [16, 0, 0], vec![2; 64], 200).unwrap();

        let (tx, rx) = create_ui_video_slot();
        assert_eq!(tx.send_latest(f1), Ok(false));
        assert_eq!(tx.send_latest(f2), Ok(true));
        assert_eq!(rx.dropped_total(), 1);

        let latest = rx.take_latest().expect("latest frame present");
        assert_eq!(latest.timestamp_us(), 200);
        assert!(rx.take_latest().is_none());

        tx.close();
        let f3 =
            UiVideoFrame::new(UiPixelFormat::Bgra, 4, 4, [16, 0, 0], vec![3; 64], 300).unwrap();
        assert!(tx.send_latest(f3).is_err());
    }

    #[test]
    fn ui_video_frame_recycles_on_drop_and_slot_overwrite_and_clears_recycler_on_clone() {
        let pool = Arc::new(Mutex::new(Vec::<Vec<u8>>::new()));
        let pool_cb = Arc::clone(&pool);
        let recycler: UiVideoBufferRecycler = Arc::new(move |mut buf| {
            if pool_cb.lock().unwrap().len() < 3 {
                buf.clear();
                pool_cb.lock().unwrap().push(buf);
            }
        });

        let data1 = vec![1u8; 64];
        let ptr1 = data1.as_ptr();
        let f1 = UiVideoFrame::new_with_recycler(
            UiPixelFormat::Bgra,
            4,
            4,
            [16, 0, 0],
            data1,
            100,
            Some(Arc::clone(&recycler)),
        )
        .unwrap();

        // Clone drops recycler handle so cloned frames never recycle their copy.
        let cloned = f1.clone();
        assert_eq!(f1, cloned);
        drop(cloned);
        assert!(pool.lock().unwrap().is_empty());

        // Overwriting an unread frame in UiVideoFrameSender recycles the replaced frame buffer.
        let (tx, rx) = create_ui_video_slot();
        assert_eq!(tx.send_latest(f1), Ok(false));
        let data2 = vec![2u8; 64];
        let ptr2 = data2.as_ptr();
        let f2 = UiVideoFrame::new_with_recycler(
            UiPixelFormat::Bgra,
            4,
            4,
            [16, 0, 0],
            data2,
            200,
            Some(Arc::clone(&recycler)),
        )
        .unwrap();
        assert_eq!(tx.send_latest(f2), Ok(true));
        let returned = pool
            .lock()
            .unwrap()
            .pop()
            .expect("overwritten frame recycled");
        assert_eq!(returned.as_ptr(), ptr1);

        // Consuming and dropping f2 recycles ptr2.
        let latest = rx.take_latest().unwrap();
        drop(latest);
        let returned2 = pool.lock().unwrap().pop().expect("dropped frame recycled");
        assert_eq!(returned2.as_ptr(), ptr2);

        // Validation error returns non-empty buffer to recycler.
        let bad = vec![0u8; 16];
        let bad_ptr = bad.as_ptr();
        assert!(UiVideoFrame::new_with_recycler(
            UiPixelFormat::Bgra,
            4,
            4,
            [16, 0, 0],
            bad,
            300,
            Some(recycler),
        )
        .is_err());
        let bad_returned = pool
            .lock()
            .unwrap()
            .pop()
            .expect("rejected buffer recycled");
        assert_eq!(bad_returned.as_ptr(), bad_ptr);
    }

    #[test]
    fn telemetry_hud_line_formats_cleanly() {
        let t = UiCallTelemetry {
            video_codec: Some(UiVideoCodec::H264),
            audio_codec: "opus".to_owned(),
            resolution: Some((1920, 1080)),
            fps: 60.0,
            video_bitrate_kbps: 6000,
            audio_bitrate_kbps: 96,
            rtt_ms: Some(12),
            packet_loss_pct: 0.5,
            encoder_backend: Some(UiEncoderBackend::Vaapi),
            encoder_implementation: None,
            e2ee_status: UiCallE2eeStatus::Locked {
                cipher: "AES-GCM".to_owned(),
                peers_verified: 1,
            },
            sample_timestamp_ms: 1000,
            ..UiCallTelemetry::default()
        };
        assert_eq!(
            t.format_hud_line(),
            "CODEC: H.264 | RES: 1920x1080 | FPS: 60 | RATE: 6096 kbps | RTT: 12ms | LOSS: 0.5% | ENC: VA-API"
        );
        assert_eq!(t.format_compact_summary(), "1920x1080 · 60fps · 12ms");

        let audio_only = UiCallTelemetry {
            rtt_ms: Some(18),
            ..Default::default()
        };
        assert_eq!(audio_only.format_compact_summary(), "Opus 48kHz · 18ms");
        assert_eq!(
            UiCallTelemetry::default().format_compact_summary(),
            "Opus 48kHz"
        );
    }

    #[test]
    fn ui_gpu_display_name_deduplicates_vendor_prefixes() {
        assert_eq!(
            format_ui_gpu_display_name(UiGpuVendor::Nvidia, "NVIDIA GeForce GTX 1650 SUPER"),
            "NVIDIA GeForce GTX 1650 SUPER"
        );
        assert_eq!(
            format_ui_gpu_display_name(UiGpuVendor::Nvidia, "NVIDIA NVIDIA GeForce GTX 1650 SUPER"),
            "NVIDIA GeForce GTX 1650 SUPER"
        );
        assert_eq!(
            format_ui_gpu_display_name(UiGpuVendor::Nvidia, "nvidia GeForce GTX 1650 SUPER"),
            "NVIDIA GeForce GTX 1650 SUPER"
        );
        assert_eq!(
            format_ui_gpu_display_name(UiGpuVendor::Nvidia, "GeForce GTX 1650 SUPER"),
            "NVIDIA GeForce GTX 1650 SUPER"
        );
        assert_eq!(
            format_ui_gpu_display_name(UiGpuVendor::Intel, "Intel(R) UHD Graphics"),
            "Intel(R) UHD Graphics"
        );
        assert_eq!(
            format_ui_gpu_display_name(UiGpuVendor::Amd, "Radeon RX 7800 XT"),
            "AMD Radeon RX 7800 XT"
        );
    }

    #[test]
    fn virtual_alsa_plugin_classifier_matches_known_plugins() {
        let virtual_plugins = [
            "null",
            "  null  ",
            "Discard all samples (playback) or generate zero samples (capture)",
            "lavrate",
            "lavrate:CARD=PCH",
            "Rate Converter Plugin Using Libav/FFmpeg Library",
            "samplerate",
            "Rate Converter Plugin Using Samplerate Library",
            "speexrate",
            "speex",
            "Rate Converter Plugin Using Speex Resampler",
            "Plugin using Speex DSP",
            "upmix",
            "Plugin for channel upmix (4,6,8)",
            "vdownmix",
            "Plugin for channel downmix (stereo) with a simple spacialization",
            "oss",
            "Open Sound System",
            "jack",
            "jack:CARD=Generic",
            "JACK Audio Connection Kit",
            "Monitor of Built-in Audio Analog Stereo",
            "alsa_output.pci.analog-stereo.monitor",
            "auto_null",
            "Dummy Output",
        ];

        for name in virtual_plugins {
            assert!(
                is_virtual_alsa_plugin(name),
                "expected `{name}` to be classified as a virtual ALSA plugin"
            );
        }
    }

    #[test]
    fn virtual_alsa_plugin_classifier_preserves_hardware_and_routing_devices() {
        let real_devices = [
            "System Default",
            "default",
            "pipewire",
            "pulse",
            "Easy Effects Source",
            "Easy Effects Sink",
            "HD-Audio Generic Analog Stereo",
            "Realtek ALC897 Analog",
            "USB Audio Device",
            "Scarlett 2i2 USB",
            "Blue Yeti Stereo Microphone",
            "Front Headphone Jack",
            "Front Mic Jack",
            "USB Mic Input (3.5mm Jack)",
            "",
        ];

        for name in real_devices {
            assert!(
                !is_virtual_alsa_plugin(name),
                "expected `{name}` NOT to be classified as a virtual ALSA plugin"
            );
        }
    }

    #[test]
    fn filter_visible_audio_devices_hides_virtual_plugins_with_selection_and_fallback_guards() {
        let dev = |name: &str, is_default: bool| UiAudioDeviceInfo {
            name: name.to_owned(),
            is_default,
            node_name: None,
            is_virtual: false,
        };

        let devices = vec![
            dev("pipewire", true),
            dev("null", false),
            dev("lavrate", false),
            dev("Easy Effects Source", false),
            dev("JACK Audio Connection Kit", false),
            dev("Front Headphone Jack", false),
            dev("Monitor of Built-in Audio Analog Stereo", false),
            dev("alsa_output.pci.analog-stereo.monitor", false),
            dev("Dummy Output", false),
        ];

        // 1. Default (`show_raw_alsa == false`): hides virtual plugins, monitors, and dummy sinks.
        let visible = filter_visible_audio_devices(&devices, None, false);
        let names: Vec<&str> = visible.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["pipewire", "Easy Effects Source", "Front Headphone Jack"]
        );

        // 2. Active selection guard: preserves selected device even if it is a virtual plugin.
        let visible_selected = filter_visible_audio_devices(&devices, Some("lavrate"), false);
        let selected_names: Vec<&str> = visible_selected.iter().map(|d| d.name.as_str()).collect();
        assert_eq!(
            selected_names,
            vec![
                "pipewire",
                "lavrate",
                "Easy Effects Source",
                "Front Headphone Jack"
            ]
        );

        // 3. `show_raw_alsa == true`: returns all devices unchanged.
        let visible_all = filter_visible_audio_devices(&devices, None, true);
        assert_eq!(visible_all.len(), devices.len());

        // 4. Defensive fallback: if all devices are virtual/dummy plugins, return full list.
        let only_virtual = vec![dev("Dummy Output", true), dev("oss", false)];
        let fallback = filter_visible_audio_devices(&only_virtual, None, false);
        assert_eq!(fallback.len(), only_virtual.len());
    }

    #[test]
    fn audio_device_warnings_cover_double_noise_suppression_and_dummy_output() {
        let inputs = vec![
            UiAudioDeviceInfo {
                name: "EasyEffects Source".to_owned(),
                is_default: true,
                node_name: Some("easyeffects_source".to_owned()),
                is_virtual: true,
            },
            UiAudioDeviceInfo {
                name: "USB Studio Mic".to_owned(),
                is_default: false,
                node_name: Some("alsa_input.usb-mic".to_owned()),
                is_virtual: false,
            },
        ];

        assert_eq!(
            should_warn_double_noise_suppression(&inputs, None, true),
            Some("EasyEffects Source".to_owned())
        );
        assert_eq!(
            should_warn_double_noise_suppression(&inputs, None, false),
            None
        );
        assert_eq!(
            should_warn_double_noise_suppression(&inputs, Some("USB Studio Mic"), true),
            None
        );
        // If pinned input is missing, falls back to OS default (EasyEffects Source).
        assert_eq!(
            should_warn_double_noise_suppression(&inputs, Some("Unplugged Mic"), true),
            Some("EasyEffects Source".to_owned())
        );

        let only_dummy = vec![UiAudioDeviceInfo {
            name: "Dummy Output".to_owned(),
            is_default: true,
            node_name: Some("auto_null".to_owned()),
            is_virtual: true,
        }];
        assert!(should_warn_dummy_output(&only_dummy, None));

        let mixed_real_default = vec![
            UiAudioDeviceInfo {
                name: "Dummy Output".to_owned(),
                is_default: false,
                node_name: Some("auto_null".to_owned()),
                is_virtual: true,
            },
            UiAudioDeviceInfo {
                name: "Headphones".to_owned(),
                is_default: true,
                node_name: Some("alsa_output.headphones".to_owned()),
                is_virtual: false,
            },
        ];
        assert!(!should_warn_dummy_output(&mixed_real_default, None));
        assert!(should_warn_dummy_output(
            &mixed_real_default,
            Some("Dummy Output")
        ));
        assert!(!should_warn_dummy_output(&[], None));
    }

    #[test]
    fn participant_state_stream_accessors_and_command_constructors() {
        let participant = UiParticipantState {
            participant_id: "@bob:hs:BDEV".to_owned(),
            user_id: "@bob:hs".to_owned(),
            device_id: "BDEV".to_owned(),
            display_name: "Bob".to_owned(),
            audio: UiParticipantAudio {
                voice_volume: 1.4,
                voice_muted: true,
                stream_volume: 0.65,
                stream_muted: false,
                soundboard_muted: false,
            },
            is_speaking: false,
            mic_muted_remotely: false,
            has_screenshare_video: true,
            screenshare_video_track_ids: vec!["TR_BOB".to_owned()],
            screenshare_video_subscribed: true,
            has_screenshare_audio: true,
            screenshare_audio_track_ids: vec!["TR_BOB_AUD".to_owned()],
            screenshare_audio_subscribed: true,
            e2ee_key_installed: true,
            testing_mic: false,
        };
        assert_eq!(participant.voice_gain(), 1.4);
        assert!(participant.voice_locally_muted());
        assert_eq!(participant.screenshare_audio_gain(), 0.65);
        assert!(!participant.screenshare_audio_locally_muted());
        assert_eq!(participant.stream_gain(UiAudioStreamKind::Voice), 1.4);
        assert_eq!(
            participant.stream_gain(UiAudioStreamKind::ScreenshareAudio),
            0.65
        );
        assert!(participant.is_stream_locally_muted(UiAudioStreamKind::Voice));
        assert!(!participant.is_stream_locally_muted(UiAudioStreamKind::ScreenshareAudio));
        assert!(participant.has_custom_audio_override());

        assert_eq!(
            RtcViewCommand::set_participant_stream_volume(
                "@bob:hs:BDEV",
                UiAudioStreamKind::ScreenshareAudio,
                1.25
            ),
            RtcViewCommand::SetParticipantAudioGain {
                participant_id: "@bob:hs:BDEV".to_owned(),
                stream: UiAudioStreamKind::ScreenshareAudio,
                gain: 1.25,
            }
        );
        assert_eq!(
            RtcViewCommand::set_participant_stream_muted(
                "@bob:hs:BDEV",
                UiAudioStreamKind::Voice,
                true
            ),
            RtcViewCommand::SetParticipantAudioMuted {
                participant_id: "@bob:hs:BDEV".to_owned(),
                stream: UiAudioStreamKind::Voice,
                muted: true,
            }
        );
    }
}
