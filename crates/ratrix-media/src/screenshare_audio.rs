#![forbid(unsafe_code)]

//! Desktop system/application audio loopback capture and 48 kHz stereo `i16` PCM normalization.
//!
//! Feeds LiveKit's `TrackSource::ScreenshareAudio` `NativeAudioSource` with exact 10 ms
//! (`480` frames/channel = `960` interleaved `i16` samples) packets while guaranteeing clean
//! thread shutdown and zero lingering PipeWire/WASAPI resources on stop or drop.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        atomic::{AtomicU32, Ordering},
        Arc,
    },
};

use serde::{Deserialize, Serialize};

use crate::{
    audio::{
        convert_interleaved_channels, AudioChannels, LinearResampler, RawAudioFrame,
        CANONICAL_AUDIO_SAMPLE_RATE_HZ,
    },
    channel::{FrameReceiver, DEFAULT_AUDIO_QUEUE_CAPACITY},
    error::{MediaError, MediaValidationError},
    traits::{AppAudioCaptureRequest, AppAudioCaptureSource, AppAudioTarget, AudioCaptureSession},
    PlatformAppAudioCapture,
};

/// Canonical sample rate for WebRTC screenshare audio (`48 kHz`).
pub const SCREENSHARE_AUDIO_SAMPLE_RATE_HZ: u32 = CANONICAL_AUDIO_SAMPLE_RATE_HZ;

/// Canonical channel count for screenshare audio (`2` = stereo).
pub const SCREENSHARE_AUDIO_CHANNELS: u32 = 2;

/// Canonical 10 ms frame count per channel at `48 kHz` (`480`).
pub const SCREENSHARE_AUDIO_FRAME_SAMPLES_PER_CHANNEL: usize = 480;

/// Canonical interleaved `i16` sample count per 10 ms stereo WebRTC frame (`480 * 2 = 960`).
pub const SCREENSHARE_AUDIO_FRAME_SAMPLES: usize =
    SCREENSHARE_AUDIO_FRAME_SAMPLES_PER_CHANNEL * SCREENSHARE_AUDIO_CHANNELS as usize;

/// Minimum allowed screenshare audio capture gain (`0.0` = muted).
pub const MIN_SCREENSHARE_AUDIO_GAIN: f32 = 0.0;

/// Maximum allowed screenshare audio capture gain (`2.0` = +6 dB boost).
pub const MAX_SCREENSHARE_AUDIO_GAIN: f32 = 2.0;

/// Default unity screenshare audio capture gain (`1.0`).
pub const DEFAULT_SCREENSHARE_AUDIO_GAIN: f32 = 1.0;

/// PipeWire node name registered for system audio loopback capture.
pub const SCREENSHARE_AUDIO_NODE_NAME: &str = "ratrix-screenshare-audio";

/// Default pre-allocated PCM ring buffer capacity (`500 ms` of 48 kHz stereo `i16`).
pub const DEFAULT_PCM_RING_CAPACITY_SAMPLES: usize = SCREENSHARE_AUDIO_FRAME_SAMPLES * 50;

/// Soft-limits an audio sample smoothly into `[-1.0, 1.0]` without hard wraparound or NaN leaks.
#[inline]
pub fn soft_limit_sample(sample: f32) -> f32 {
    if !sample.is_finite() {
        return 0.0;
    }
    const KNEE: f32 = 0.9;
    let abs = sample.abs();
    if abs <= KNEE {
        sample
    } else {
        // Smooth asymptotic knee approaching ±1.0 for arbitrarily loud sums.
        let excess = abs - KNEE;
        let compressed = KNEE + (1.0 - KNEE) * (excess / (excess + (1.0 - KNEE)));
        compressed.copysign(sample).clamp(-1.0, 1.0)
    }
}

/// Sums multiple interleaved `f32` PCM sources into `dst` (reusing `dst`'s allocation) and applies
/// [`soft_limit_sample`] so multi-app mixes never clip, wrap, or leak NaN/Inf samples.
pub fn mix_f32_sources_soft_limited(sources: &[&[f32]], dst: &mut Vec<f32>) {
    let max_len = sources.iter().map(|s| s.len()).max().unwrap_or(0);
    dst.clear();
    if max_len == 0 {
        return;
    }
    dst.resize(max_len, 0.0);
    for src in sources {
        for (acc, &sample) in dst.iter_mut().zip(src.iter()) {
            if sample.is_finite() {
                *acc += sample;
            }
        }
    }
    for s in dst.iter_mut() {
        *s = soft_limit_sample(*s);
    }
}

/// Grouped active audio-producing application entry for selective screenshare audio capture.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioAppEntry {
    /// Canonical lowercase process/binary/application identity used for filter matching.
    pub app_id: String,
    /// Human-friendly grouped label (e.g. `"Firefox"`, `"Rocket League"`, `"Spotify"`).
    pub display_name: String,
    /// Number of active output audio streams grouped into this application.
    pub stream_count: usize,
    /// Active platform process IDs associated with this application (sorted, deduplicated).
    #[serde(default)]
    pub process_ids: Vec<u32>,
    /// Active platform node/session identifiers associated with this application (sorted, deduplicated).
    #[serde(default)]
    pub node_names: Vec<String>,
    /// Optional normalized executable/binary name reported by the OS.
    #[serde(default)]
    pub binary_name: Option<String>,
}

/// Mode controlling which desktop applications are included in screenshare audio capture.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ScreenshareAudioFilterMode {
    /// Capture all desktop audio EXCEPT apps in `app_ids` (ALWAYS excludes Ratrix's own playback
    /// and EasyEffects internal loop nodes so voice echo is impossible).
    #[default]
    ExcludeApps,
    /// Capture ONLY apps in `app_ids`, silencing notifications and all other apps (still strictly
    /// forbids Ratrix self-capture and EasyEffects internal loop nodes).
    IncludeApps,
}

/// Serializable per-app screenshare audio filter persisted across sessions and updated live
/// mid-stream without restarting video capture/encoding.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct ScreenshareAudioFilter {
    #[serde(default)]
    pub mode: ScreenshareAudioFilterMode,
    #[serde(default)]
    pub app_ids: Vec<String>,
}

impl ScreenshareAudioFilter {
    /// Creates an [`ScreenshareAudioFilterMode::ExcludeApps`] filter with normalized `app_ids`.
    pub fn exclude<I, S>(app_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            mode: ScreenshareAudioFilterMode::ExcludeApps,
            app_ids: app_ids.into_iter().map(|s| s.as_ref().to_owned()).collect(),
        }
        .sanitized()
    }

    /// Creates an [`ScreenshareAudioFilterMode::IncludeApps`] filter with normalized `app_ids`.
    pub fn include<I, S>(app_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        Self {
            mode: ScreenshareAudioFilterMode::IncludeApps,
            app_ids: app_ids.into_iter().map(|s| s.as_ref().to_owned()).collect(),
        }
        .sanitized()
    }

    /// Returns a normalized, sorted, deduplicated copy with empty and forbidden IDs stripped.
    pub fn sanitized(&self) -> Self {
        let mut set = BTreeSet::new();
        for raw in &self.app_ids {
            let id = canonicalize_audio_app_id(raw);
            if !id.is_empty() && !is_always_excluded_audio_label(Some(&id)) {
                set.insert(id);
            }
        }
        Self {
            mode: self.mode,
            app_ids: set.into_iter().collect(),
        }
    }

    /// Sanitizes this filter in place.
    pub fn sanitize_in_place(&mut self) {
        *self = self.sanitized();
    }

    /// Returns `true` when this filter captures all desktop audio (default `ExcludeApps` with an
    /// empty exclusion list — enables the Windows single-client self-exclusion fast path).
    #[inline]
    pub fn is_all_desktop_default(&self) -> bool {
        self.mode == ScreenshareAudioFilterMode::ExcludeApps
            && self.app_ids.iter().all(|id| {
                let c = canonicalize_audio_app_id(id);
                c.is_empty() || is_always_excluded_audio_label(Some(&c))
            })
    }

    /// Returns `true` if `app_id` (canonicalized) is listed in `self.app_ids`.
    pub fn contains_app_id(&self, app_id: &str) -> bool {
        let canon = canonicalize_audio_app_id(app_id);
        if canon.is_empty() {
            return false;
        }
        self.app_ids
            .iter()
            .any(|existing| canonicalize_audio_app_id(existing) == canon)
    }

    /// Returns `true` if an application with canonical `app_id` should be captured under this filter.
    ///
    /// Ratrix and EasyEffects internal identifiers ALWAYS return `false` in both modes.
    pub fn is_app_captured(&self, app_id: &str) -> bool {
        let canon = canonicalize_audio_app_id(app_id);
        if canon.is_empty() || is_always_excluded_audio_label(Some(&canon)) {
            return false;
        }
        let listed = self.contains_app_id(&canon);
        match self.mode {
            ScreenshareAudioFilterMode::ExcludeApps => !listed,
            ScreenshareAudioFilterMode::IncludeApps => listed,
        }
    }

    /// Sets whether `app_id` should be captured under the current mode, keeping `app_ids` sorted
    /// and deduplicated and refusing forbidden self/EasyEffects IDs.
    pub fn set_app_captured(&mut self, app_id: &str, captured: bool) {
        self.sanitize_in_place();
        let canon = canonicalize_audio_app_id(app_id);
        if canon.is_empty() || is_always_excluded_audio_label(Some(&canon)) {
            return;
        }
        let should_be_listed = match self.mode {
            ScreenshareAudioFilterMode::ExcludeApps => !captured,
            ScreenshareAudioFilterMode::IncludeApps => captured,
        };
        if should_be_listed {
            if let Err(idx) = self.app_ids.binary_search(&canon) {
                self.app_ids.insert(idx, canon);
            }
        } else if let Ok(idx) = self.app_ids.binary_search(&canon) {
            self.app_ids.remove(idx);
        }
    }

    /// Flips capture state for `app_id` in the current mode and returns the resulting capture state.
    pub fn toggle_app_captured(&mut self, app_id: &str) -> bool {
        let next = !self.is_app_captured(app_id);
        self.set_app_captured(app_id, next);
        self.is_app_captured(app_id)
    }

    /// Returns `true` when an OS audio stream (PipeWire node or WASAPI session) should be captured.
    ///
    /// Enforces unconditional Ratrix self-exclusion (`self_pid` + Ratrix labels) and EasyEffects /
    /// virtual monitor exclusion BEFORE checking `ExcludeApps` or `IncludeApps`.
    pub fn matches_stream(
        &self,
        self_pid: u32,
        pid: Option<u32>,
        node_name: Option<&str>,
        app_name: Option<&str>,
        binary_name: Option<&str>,
    ) -> bool {
        if is_always_excluded_audio_source(self_pid, pid, node_name, app_name, binary_name) {
            return false;
        }
        let Some((primary_id, _)) = derive_audio_app_identity(app_name, binary_name, node_name)
        else {
            return false;
        };

        // Check primary canonical ID plus non-wrapper secondary identifiers so cross-platform or
        // Wine/Electron stream labels remain resilient.
        let mut candidates = Vec::with_capacity(4);
        candidates.push(primary_id);
        if let Some(bin) = binary_name {
            let c = canonicalize_audio_app_id(bin);
            if !c.is_empty() && !is_generic_wrapper_binary(&c) && !candidates.contains(&c) {
                candidates.push(c);
            }
        }
        if let Some(app) = app_name {
            let c = canonicalize_audio_app_id(app);
            if !c.is_empty() && !is_generic_audio_engine_label(&c) && !candidates.contains(&c) {
                candidates.push(c);
            }
        }

        let any_listed = candidates.iter().any(|c| self.contains_app_id(c));
        match self.mode {
            ScreenshareAudioFilterMode::ExcludeApps => !any_listed,
            ScreenshareAudioFilterMode::IncludeApps => any_listed,
        }
    }
}

/// Raw OS-reported audio output stream metadata fed into [`group_audio_app_entries`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawAudioAppStream {
    pub pid: Option<u32>,
    pub node_name: Option<String>,
    pub app_name: Option<String>,
    pub binary_name: Option<String>,
}

/// Canonicalizes a process/binary/application name into a stable lowercase `app_id`.
///
/// Strips directory paths (`/` or `\`), trailing `.exe` suffix, and trims/collapses whitespace.
pub fn canonicalize_audio_app_id(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    if base.is_empty() {
        return String::new();
    }
    let lower = base.to_ascii_lowercase();
    let stripped = lower.strip_suffix(".exe").unwrap_or(&lower).trim();
    let mut out = String::with_capacity(stripped.len());
    let mut prev_space = false;
    for ch in stripped.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_owned()
}

/// Returns `true` for generic runtime/wrapper executables that host unrelated apps
/// (e.g. Wine/Proton preloaders, Java, Python) and must not collapse distinct apps into one ID.
pub fn is_generic_wrapper_binary(normalized: &str) -> bool {
    matches!(
        normalized,
        "wine-preloader"
            | "wine64-preloader"
            | "wine"
            | "wine64"
            | "wineserver"
            | "java"
            | "javaw"
            | "python"
            | "python3"
            | "electron"
            | "flatpak-session-helper"
    ) || normalized.starts_with("python3.")
        || normalized.starts_with("python2")
}

fn is_generic_audio_engine_label(normalized: &str) -> bool {
    matches!(
        normalized,
        "webrtc voiceengine"
            | "audioipc server"
            | "audioipc"
            | "cubeb"
            | "fmod"
            | "fmod audio"
            | "openal"
            | "openal soft"
            | "sdl"
            | "application audio"
    ) || normalized.starts_with("alsa plug-in")
}

/// Returns `true` when a node/app/binary label belongs to Ratrix itself (voice, playback,
/// soundboard, voice notes, or screenshare capture streams).
pub fn is_ratrix_own_audio_label(raw: Option<&str>) -> bool {
    let Some(s) = raw else {
        return false;
    };
    let low = s.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    let canon = canonicalize_audio_app_id(&low);
    low == "ratrix"
        || canon == "ratrix"
        || low.contains("alsa_playback.ratrix")
        || low.contains("pipewire alsa [ratrix]")
        || low.contains("ratrix-screenshare-audio")
        || low.contains("ratrix-app-audio-capture")
        || low.contains("ratrix-sys-app-capture")
        || low.contains("ratrix-voice-mic")
        || low.contains("ratrix-voice-out")
        || low.contains("ratrix-soundboard-out")
        || low.contains("ratrix-voice-note-mic")
}

/// Returns `true` for labels that must ALWAYS be excluded from screenshare audio capture and
/// app enumeration: Ratrix itself, EasyEffects internal filter/sink/source nodes, and virtual
/// monitor plumbing.
pub fn is_always_excluded_audio_label(raw: Option<&str>) -> bool {
    if is_ratrix_own_audio_label(raw) {
        return true;
    }
    let Some(s) = raw else {
        return false;
    };
    let low = s.trim().to_ascii_lowercase();
    if low.is_empty() {
        return false;
    }
    let canon = canonicalize_audio_app_id(&low);
    low == "easyeffects"
        || canon == "easyeffects"
        || low.starts_with("ee_soe_")
        || low.starts_with("ee_sie_")
        || low == "easyeffects_sink"
        || low == "easyeffects_source"
        || low.starts_with("easyeffects_sink.")
        || low.starts_with("easyeffects_source.")
        || low.ends_with(".monitor")
        || low == "auto_null"
        || low == "dummy output"
}

/// Returns `true` when an OS audio stream belongs to Ratrix itself or EasyEffects/virtual plumbing
/// and must ALWAYS be excluded regardless of user filter mode.
pub fn is_always_excluded_audio_source(
    self_pid: u32,
    pid: Option<u32>,
    node_name: Option<&str>,
    app_name: Option<&str>,
    binary_name: Option<&str>,
) -> bool {
    if pid == Some(self_pid) {
        return true;
    }
    is_always_excluded_audio_label(node_name)
        || is_always_excluded_audio_label(app_name)
        || is_always_excluded_audio_label(binary_name)
}

fn humanize_app_label(raw: &str) -> String {
    let trimmed = raw.trim();
    let base = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed).trim();
    let without_exe = if base.len() >= 4 && base[base.len() - 4..].eq_ignore_ascii_case(".exe") {
        &base[..base.len() - 4]
    } else {
        base
    };
    if without_exe.chars().any(|c| c.is_uppercase()) {
        return without_exe.to_owned();
    }
    let mut chars = without_exe.chars();
    match chars.next() {
        Some(first) => {
            let mut s = String::with_capacity(without_exe.len());
            for up in first.to_uppercase() {
                s.push(up);
            }
            s.push_str(chars.as_str());
            s
        }
        None => String::new(),
    }
}

/// Derives `(canonical_app_id, human_display_name)` from OS stream metadata.
///
/// Returns `None` if all fields are empty or if any field is an unconditionally excluded source
/// (Ratrix or EasyEffects/virtual monitor plumbing).
pub fn derive_audio_app_identity(
    app_name: Option<&str>,
    binary_name: Option<&str>,
    node_name: Option<&str>,
) -> Option<(String, String)> {
    if is_always_excluded_audio_label(node_name)
        || is_always_excluded_audio_label(app_name)
        || is_always_excluded_audio_label(binary_name)
    {
        return None;
    }

    fn clean_opt(raw: Option<&str>) -> Option<&str> {
        raw.map(str::trim).filter(|s| !s.is_empty())
    }
    let app_clean = clean_opt(app_name);
    let bin_clean = clean_opt(binary_name);
    let node_clean = clean_opt(node_name);

    let bin_id = bin_clean
        .map(canonicalize_audio_app_id)
        .filter(|id| !id.is_empty() && !is_generic_wrapper_binary(id));
    let app_id_cand = app_clean
        .map(canonicalize_audio_app_id)
        .filter(|id| !id.is_empty() && !is_generic_audio_engine_label(id));
    let node_id_cand = node_clean
        .map(canonicalize_audio_app_id)
        .filter(|id| !id.is_empty() && !is_generic_audio_engine_label(id));

    let app_id = bin_id
        .or(app_id_cand)
        .or(node_id_cand)
        .or_else(|| {
            app_clean
                .map(canonicalize_audio_app_id)
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            node_clean
                .map(canonicalize_audio_app_id)
                .filter(|s| !s.is_empty())
        })?;

    let display_name = app_clean
        .filter(|s| !is_generic_audio_engine_label(&canonicalize_audio_app_id(s)))
        .map(humanize_app_label)
        .or_else(|| {
            bin_clean
                .filter(|s| !is_generic_wrapper_binary(&canonicalize_audio_app_id(s)))
                .map(humanize_app_label)
        })
        .or_else(|| {
            node_clean
                .filter(|s| !is_generic_audio_engine_label(&canonicalize_audio_app_id(s)))
                .map(humanize_app_label)
        })
        .or_else(|| app_clean.map(humanize_app_label))
        .or_else(|| node_clean.map(humanize_app_label))
        .unwrap_or_else(|| humanize_app_label(&app_id));

    Some((app_id, display_name))
}

/// Groups raw OS output audio streams into deduplicated [`AudioAppEntry`] items sorted
/// alphabetically by `display_name`, unconditionally excluding Ratrix and EasyEffects/monitors.
pub fn group_audio_app_entries(streams: &[RawAudioAppStream], self_pid: u32) -> Vec<AudioAppEntry> {
    struct Acc {
        display_name: String,
        stream_count: usize,
        process_ids: BTreeSet<u32>,
        node_names: BTreeSet<String>,
        binary_name: Option<String>,
    }

    let mut grouped: BTreeMap<String, Acc> = BTreeMap::new();
    for s in streams {
        if is_always_excluded_audio_source(
            self_pid,
            s.pid,
            s.node_name.as_deref(),
            s.app_name.as_deref(),
            s.binary_name.as_deref(),
        ) {
            continue;
        }
        let Some((app_id, display_name)) = derive_audio_app_identity(
            s.app_name.as_deref(),
            s.binary_name.as_deref(),
            s.node_name.as_deref(),
        ) else {
            continue;
        };

        let entry = grouped.entry(app_id).or_insert_with(|| Acc {
            display_name: display_name.clone(),
            stream_count: 0,
            process_ids: BTreeSet::new(),
            node_names: BTreeSet::new(),
            binary_name: None,
        });
        entry.stream_count = entry.stream_count.saturating_add(1);
        if let Some(pid) = s.pid.filter(|&p| p != 0) {
            entry.process_ids.insert(pid);
        }
        if let Some(node) = s
            .node_name
            .as_deref()
            .map(str::trim)
            .filter(|n| !n.is_empty())
        {
            entry.node_names.insert(node.to_owned());
        }
        if entry.binary_name.is_none() {
            if let Some(bin) = s
                .binary_name
                .as_deref()
                .map(canonicalize_audio_app_id)
                .filter(|b| !b.is_empty() && !is_generic_wrapper_binary(b))
            {
                entry.binary_name = Some(bin);
            }
        }
        // Prefer a richer human-friendly display name if the initial one was all-lowercase.
        if !entry.display_name.chars().any(|c| c.is_uppercase())
            && display_name.chars().any(|c| c.is_uppercase())
        {
            entry.display_name = display_name;
        }
    }

    let mut out: Vec<AudioAppEntry> = grouped
        .into_iter()
        .map(|(app_id, acc)| AudioAppEntry {
            app_id,
            display_name: acc.display_name,
            stream_count: acc.stream_count,
            process_ids: acc.process_ids.into_iter().collect(),
            node_names: acc.node_names.into_iter().collect(),
            binary_name: acc.binary_name,
        })
        .collect();
    out.sort_by(|a, b| {
        a.display_name
            .to_ascii_lowercase()
            .cmp(&b.display_name.to_ascii_lowercase())
            .then_with(|| a.app_id.cmp(&b.app_id))
    });
    out
}

/// Lazily enumerates currently active audio-producing desktop applications grouped by canonical
/// `app_id`, always filtering out Ratrix itself and EasyEffects/virtual monitor plumbing.
///
/// Never polled on idle: callers should invoke this only when opening the Encoder Rack / audio
/// selector or when the user explicitly clicks `[REFRESH]`.
pub async fn enumerate_audio_apps() -> Result<Vec<AudioAppEntry>, MediaError> {
    PlatformAppAudioCapture.enumerate_audio_apps().await
}

/// Validates a screenshare audio gain scalar (`0.0..=2.0`, finite).
pub fn validate_screenshare_audio_gain(gain: f32) -> Result<f32, MediaValidationError> {
    if !gain.is_finite()
        || !(MIN_SCREENSHARE_AUDIO_GAIN..=MAX_SCREENSHARE_AUDIO_GAIN).contains(&gain)
    {
        return Err(MediaValidationError::InvalidGain {
            gain_str: format!("{gain}"),
        });
    }
    Ok(gain)
}

/// Converts normalized `f32` PCM samples into clamped `i16` samples scaled by `gain` into `dst`.
pub fn f32_to_i16_with_gain_into(src: &[f32], gain: f32, dst: &mut Vec<i16>) {
    dst.clear();
    dst.reserve(src.len());
    let safe_gain = if gain.is_finite() {
        gain.clamp(MIN_SCREENSHARE_AUDIO_GAIN, MAX_SCREENSHARE_AUDIO_GAIN)
    } else {
        0.0
    };
    for &s in src {
        let scaled = if s.is_finite() {
            (s * safe_gain).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        dst.push((scaled * 32_767.0).round() as i16);
    }
}

/// Converts normalized `f32` PCM samples into clamped `i16` samples scaled by `gain`.
pub fn f32_to_i16_stereo_clamped(src: &[f32], gain: f32) -> Vec<i16> {
    let mut out = Vec::with_capacity(src.len());
    f32_to_i16_with_gain_into(src, gain, &mut out);
    out
}

/// Exact 10 ms (`480` frames/channel = `960` samples) 48 kHz stereo `i16` PCM WebRTC audio frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScreenshareAudioPcmFrame {
    samples: Vec<i16>,
    timestamp_us: u64,
}

impl ScreenshareAudioPcmFrame {
    /// Returns the `960` interleaved stereo `i16` samples.
    #[inline]
    pub fn samples(&self) -> &[i16] {
        &self.samples
    }

    /// Consumes the frame and returns its `960` interleaved stereo `i16` samples.
    #[inline]
    pub fn into_samples(self) -> Vec<i16> {
        self.samples
    }

    #[inline]
    pub const fn sample_rate_hz(&self) -> u32 {
        SCREENSHARE_AUDIO_SAMPLE_RATE_HZ
    }

    #[inline]
    pub const fn channels(&self) -> u32 {
        SCREENSHARE_AUDIO_CHANNELS
    }

    #[inline]
    pub const fn samples_per_channel(&self) -> usize {
        SCREENSHARE_AUDIO_FRAME_SAMPLES_PER_CHANNEL
    }

    #[inline]
    pub const fn timestamp_us(&self) -> u64 {
        self.timestamp_us
    }
}

/// Fixed-capacity pre-allocated `i16` PCM ring buffer with drop-oldest overflow and underrun metrics.
#[derive(Debug, Clone)]
pub struct BoundedPcmRingBuffer {
    buf: Vec<i16>,
    cap: usize,
    read_pos: usize,
    write_pos: usize,
    len: usize,
    overflow_samples_total: u64,
    underrun_events_total: u64,
}

impl BoundedPcmRingBuffer {
    /// Allocates a fixed-capacity ring buffer (`capacity_samples` clamped to at least `1`).
    pub fn new(capacity_samples: usize) -> Self {
        let cap = capacity_samples.max(1);
        Self {
            buf: vec![0; cap],
            cap,
            read_pos: 0,
            write_pos: 0,
            len: 0,
            overflow_samples_total: 0,
            underrun_events_total: 0,
        }
    }

    /// Pushes `samples` without allocating, evicting the oldest unread samples on overflow.
    /// Returns the number of evicted samples.
    pub fn push_drop_oldest(&mut self, samples: &[i16]) -> usize {
        let mut evicted = 0usize;
        for &s in samples {
            if self.len == self.cap {
                self.read_pos = (self.read_pos + 1) % self.cap;
                self.len -= 1;
                evicted += 1;
                self.overflow_samples_total = self.overflow_samples_total.saturating_add(1);
            }
            self.buf[self.write_pos] = s;
            self.write_pos = (self.write_pos + 1) % self.cap;
            self.len += 1;
        }
        evicted
    }

    /// Pops `dst.len()` samples if available; returns `false` and records an underrun otherwise.
    pub fn pop_exact(&mut self, dst: &mut [i16]) -> bool {
        if self.len < dst.len() {
            if !dst.is_empty() {
                self.underrun_events_total = self.underrun_events_total.saturating_add(1);
            }
            return false;
        }
        for slot in dst.iter_mut() {
            *slot = self.buf[self.read_pos];
            self.read_pos = (self.read_pos + 1) % self.cap;
        }
        self.len -= dst.len();
        true
    }

    /// Pops up to `dst.len()` samples, zero-filling the remainder and recording an underrun if short.
    /// Returns the number of real samples popped before any silence padding.
    pub fn pop_into_or_silence(&mut self, dst: &mut [i16]) -> usize {
        let count = dst.len().min(self.len);
        for slot in dst.iter_mut().take(count) {
            *slot = self.buf[self.read_pos];
            self.read_pos = (self.read_pos + 1) % self.cap;
        }
        self.len -= count;
        if count < dst.len() {
            dst[count..].fill(0);
            self.underrun_events_total = self.underrun_events_total.saturating_add(1);
        }
        count
    }

    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    #[inline]
    pub const fn capacity(&self) -> usize {
        self.cap
    }

    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    pub const fn overflow_samples_total(&self) -> u64 {
        self.overflow_samples_total
    }

    #[inline]
    pub const fn underrun_events_total(&self) -> u64 {
        self.underrun_events_total
    }

    #[inline]
    pub fn clear(&mut self) {
        self.read_pos = 0;
        self.write_pos = 0;
        self.len = 0;
    }
}

/// Stateful normalizer turning arbitrary host `f32` PCM into exact 10 ms 48 kHz stereo `i16` frames.
#[derive(Debug, Clone)]
pub struct ScreenshareAudioNormalizer {
    src_rate_hz: u32,
    src_channels: usize,
    gain: f32,
    resampler: Option<LinearResampler>,
    ring: BoundedPcmRingBuffer,
    scratch_mix_f32: Vec<f32>,
    scratch_i16: Vec<i16>,
    next_timestamp_us: u64,
}

impl ScreenshareAudioNormalizer {
    /// Creates a normalizer from `(src_rate_hz, src_channels)` to `48 kHz` stereo `i16` 10 ms chunks.
    pub fn new(src_rate_hz: u32, src_channels: usize) -> Result<Self, MediaValidationError> {
        Self::with_ring_capacity(src_rate_hz, src_channels, DEFAULT_PCM_RING_CAPACITY_SAMPLES)
    }

    /// Creates a normalizer with an explicit `i16` ring buffer capacity.
    pub fn with_ring_capacity(
        src_rate_hz: u32,
        src_channels: usize,
        ring_capacity_samples: usize,
    ) -> Result<Self, MediaValidationError> {
        if src_rate_hz == 0 {
            return Err(MediaValidationError::InvalidSampleRate {
                sample_rate_hz: src_rate_hz,
            });
        }
        if src_channels == 0 {
            return Err(MediaValidationError::InvalidChannelCount {
                channels: src_channels,
            });
        }
        let resampler = if src_rate_hz != SCREENSHARE_AUDIO_SAMPLE_RATE_HZ {
            Some(LinearResampler::new(
                AudioChannels::Stereo,
                src_rate_hz,
                SCREENSHARE_AUDIO_SAMPLE_RATE_HZ,
            )?)
        } else {
            None
        };
        Ok(Self {
            src_rate_hz,
            src_channels,
            gain: DEFAULT_SCREENSHARE_AUDIO_GAIN,
            resampler,
            ring: BoundedPcmRingBuffer::new(
                ring_capacity_samples.max(SCREENSHARE_AUDIO_FRAME_SAMPLES),
            ),
            scratch_mix_f32: Vec::with_capacity(SCREENSHARE_AUDIO_FRAME_SAMPLES * 2),
            scratch_i16: Vec::with_capacity(SCREENSHARE_AUDIO_FRAME_SAMPLES * 2),
            next_timestamp_us: 0,
        })
    }

    #[inline]
    pub const fn gain(&self) -> f32 {
        self.gain
    }

    pub fn set_gain(&mut self, gain: f32) -> Result<(), MediaValidationError> {
        self.gain = validate_screenshare_audio_gain(gain)?;
        Ok(())
    }

    /// Pushes interleaved `f32` samples at `(src_rate_hz, src_channels)` and emits all ready 10 ms
    /// (`480` frames/ch = `960` stereo `i16` samples) packets.
    pub fn push_f32(
        &mut self,
        samples: &[f32],
    ) -> Result<Vec<ScreenshareAudioPcmFrame>, MediaValidationError> {
        if samples.is_empty() {
            return Ok(Vec::new());
        }
        let stereo_f32 =
            convert_interleaved_channels(samples, self.src_channels, AudioChannels::Stereo)?;
        let canonical = if self.src_rate_hz == SCREENSHARE_AUDIO_SAMPLE_RATE_HZ {
            stereo_f32
        } else if let Some(rs) = self.resampler.as_mut() {
            rs.process(&stereo_f32)?
        } else {
            stereo_f32
        };

        f32_to_i16_with_gain_into(&canonical, self.gain, &mut self.scratch_i16);
        let _ = self.ring.push_drop_oldest(&self.scratch_i16);

        let mut frames = Vec::with_capacity(self.ring.len() / SCREENSHARE_AUDIO_FRAME_SAMPLES);
        while self.ring.len() >= SCREENSHARE_AUDIO_FRAME_SAMPLES {
            let mut chunk = vec![0i16; SCREENSHARE_AUDIO_FRAME_SAMPLES];
            if !self.ring.pop_exact(&mut chunk) {
                break;
            }
            frames.push(ScreenshareAudioPcmFrame {
                samples: chunk,
                timestamp_us: self.next_timestamp_us,
            });
            self.next_timestamp_us = self.next_timestamp_us.saturating_add(10_000);
        }
        Ok(frames)
    }

    /// Sums multiple active app `f32` sources with soft peak limiting into a reusable scratch
    /// buffer and normalizes the mixed result into exact 10 ms 48 kHz stereo `i16` frames.
    pub fn push_mixed_f32_sources(
        &mut self,
        sources: &[&[f32]],
    ) -> Result<Vec<ScreenshareAudioPcmFrame>, MediaValidationError> {
        if sources.is_empty() {
            return Ok(Vec::new());
        }
        let mut mixed = std::mem::take(&mut self.scratch_mix_f32);
        mix_f32_sources_soft_limited(sources, &mut mixed);
        let result = self.push_f32(&mixed);
        self.scratch_mix_f32 = mixed;
        result
    }

    #[inline]
    pub const fn ring_len(&self) -> usize {
        self.ring.len()
    }

    #[inline]
    pub const fn overflow_samples_total(&self) -> u64 {
        self.ring.overflow_samples_total()
    }

    #[inline]
    pub const fn underrun_events_total(&self) -> u64 {
        self.ring.underrun_events_total()
    }
}

/// Configuration for [`ScreenshareAudioCapturer`].
#[derive(Debug, Clone, PartialEq)]
pub struct ScreenshareAudioConfig {
    pub target: AppAudioTarget,
    pub gain: f32,
    pub queue_capacity: usize,
    pub audio_filter: ScreenshareAudioFilter,
}

impl Default for ScreenshareAudioConfig {
    fn default() -> Self {
        Self {
            target: AppAudioTarget::SystemLoopback,
            gain: DEFAULT_SCREENSHARE_AUDIO_GAIN,
            queue_capacity: DEFAULT_AUDIO_QUEUE_CAPACITY,
            audio_filter: ScreenshareAudioFilter::default(),
        }
    }
}

/// Desktop system/application loopback audio capturer targeting 48 kHz stereo frames.
#[derive(Debug, Default, Clone, Copy)]
pub struct ScreenshareAudioCapturer;

impl ScreenshareAudioCapturer {
    /// Starts desktop/application audio loopback capture using the default system loopback target.
    pub async fn start_system_loopback() -> Result<ScreenshareAudioHandle, MediaError> {
        Self::start(ScreenshareAudioConfig::default()).await
    }

    /// Starts desktop/application audio loopback capture with explicit [`ScreenshareAudioConfig`].
    pub async fn start(
        config: ScreenshareAudioConfig,
    ) -> Result<ScreenshareAudioHandle, MediaError> {
        let gain = validate_screenshare_audio_gain(config.gain)?;
        let session = PlatformAppAudioCapture
            .start_capture(AppAudioCaptureRequest {
                target: config.target,
                channels: AudioChannels::Stereo,
                queue_capacity: config.queue_capacity,
                audio_filter: config.audio_filter.sanitized(),
            })
            .await?;

        Ok(ScreenshareAudioHandle {
            session,
            gain_bits: Arc::new(AtomicU32::new(gain.to_bits())),
        })
    }
}

/// Owned handle/guard for an active screenshare desktop audio capture stream.
///
/// Calling [`stop`](Self::stop) disconnects the OS stream, quits the PipeWire/WASAPI loop, and
/// joins the worker thread. Dropping outside a Tokio runtime synchronously joins via
/// [`stop_blocking`](Self::stop_blocking); dropping inside Tokio immediately signals non-blocking
/// stream teardown so the worker exits without stalling the reactor.
pub struct ScreenshareAudioHandle {
    session: AudioCaptureSession,
    gain_bits: Arc<AtomicU32>,
}

impl ScreenshareAudioHandle {
    /// Takes ownership of the canonical `48 kHz` stereo [`RawAudioFrame`] receiver.
    #[inline]
    pub fn take_receiver(&mut self) -> Option<FrameReceiver<RawAudioFrame>> {
        self.session.take_receiver()
    }

    /// Takes ownership of the optional unexpected-end/error notification receiver.
    #[inline]
    pub fn take_ended_receiver(&mut self) -> Option<flume::Receiver<Option<String>>> {
        self.session.take_ended_receiver()
    }

    /// Returns any non-fatal degraded-mode startup warning (e.g. Windows `< 20348` full loopback).
    #[inline]
    pub fn startup_warning(&self) -> Option<&str> {
        self.session.startup_warning()
    }

    #[inline]
    pub fn target(&self) -> &AppAudioTarget {
        self.session.target()
    }

    /// Updates the active per-app screenshare audio filter in place without stopping capture.
    #[inline]
    pub fn update_filter(&self, filter: &ScreenshareAudioFilter) {
        self.session.update_filter(&filter.sanitized());
    }

    #[inline]
    pub fn gain(&self) -> f32 {
        f32::from_bits(self.gain_bits.load(Ordering::Acquire))
    }

    pub fn set_gain(&self, gain: f32) -> Result<(), MediaValidationError> {
        let valid = validate_screenshare_audio_gain(gain)?;
        self.gain_bits.store(valid.to_bits(), Ordering::Release);
        Ok(())
    }

    /// Gracefully disconnects the capture stream, quits its mainloop, and awaits thread join.
    pub async fn stop(&mut self) -> Result<(), MediaError> {
        self.session.stop().await
    }

    /// Synchronously disconnects the capture stream and joins its worker thread.
    pub fn stop_blocking(&mut self) {
        self.session.stop_blocking();
    }
}

impl Drop for ScreenshareAudioHandle {
    fn drop(&mut self) {
        if tokio::runtime::Handle::try_current().is_err() {
            self.session.stop_blocking();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f32_to_i16_stereo_clamping_non_finite_and_gain_scaling() {
        assert_eq!(
            f32_to_i16_stereo_clamped(&[0.0, 0.5, -0.5, 1.5, -1.5, f32::NAN, f32::INFINITY], 1.0),
            vec![0, 16384, -16384, 32767, -32767, 0, 0]
        );
        assert_eq!(
            f32_to_i16_stereo_clamped(&[0.25, -0.5, 0.8], 2.0),
            vec![16384, -32767, 32767]
        );
        assert_eq!(f32_to_i16_stereo_clamped(&[0.5, -0.5], 0.0), vec![0, 0]);

        assert!(validate_screenshare_audio_gain(0.0).is_ok());
        assert!(validate_screenshare_audio_gain(1.0).is_ok());
        assert!(validate_screenshare_audio_gain(2.0).is_ok());
        assert!(matches!(
            validate_screenshare_audio_gain(-0.1),
            Err(MediaValidationError::InvalidGain { .. })
        ));
        assert!(matches!(
            validate_screenshare_audio_gain(2.1),
            Err(MediaValidationError::InvalidGain { .. })
        ));
        assert!(matches!(
            validate_screenshare_audio_gain(f32::NAN),
            Err(MediaValidationError::InvalidGain { .. })
        ));
    }

    #[test]
    fn normalizer_mono_to_stereo_upmix_and_exact_10ms_chunking() {
        let mut norm = ScreenshareAudioNormalizer::new(48_000, 1).unwrap();

        let part1 = vec![0.25_f32; 200];
        let part2 = vec![-0.5_f32; 280];
        assert!(norm.push_f32(&part1).unwrap().is_empty());
        assert_eq!(norm.ring_len(), 400);

        let frames = norm.push_f32(&part2).unwrap();
        assert_eq!(frames.len(), 1);
        assert_eq!(norm.ring_len(), 0);

        let f = &frames[0];
        assert_eq!(f.sample_rate_hz(), 48_000);
        assert_eq!(f.channels(), 2);
        assert_eq!(f.samples_per_channel(), 480);
        assert_eq!(f.samples().len(), 960);
        assert_eq!(f.timestamp_us(), 0);
        // First 200 frames duplicated to L == R == 0.25 * 32767 = 8192
        assert_eq!(f.samples()[0], 8192);
        assert_eq!(f.samples()[1], 8192);
        // Last frame duplicated to L == R == -0.5 * 32767 = -16384
        assert_eq!(f.samples()[958], -16384);
        assert_eq!(f.samples()[959], -16384);

        let frames2 = norm.push_f32(&vec![0.1_f32; 480]).unwrap();
        assert_eq!(frames2.len(), 1);
        assert_eq!(frames2[0].timestamp_us(), 10_000);
    }

    #[test]
    fn normalizer_resamples_44100_to_48000_into_exact_10ms_stereo_chunks() {
        let mut norm = ScreenshareAudioNormalizer::new(44_100, 2).unwrap();
        let in_frames = 4_410usize; // 100 ms at 44.1 kHz
        let ramp: Vec<f32> = (0..in_frames)
            .flat_map(|i| {
                let v = (i as f32 / in_frames as f32) * 0.8;
                [v, -v]
            })
            .collect();

        let frames = norm.push_f32(&ramp).unwrap();
        assert_eq!(frames.len(), 9);
        for (idx, frame) in frames.iter().enumerate() {
            assert_eq!(frame.samples().len(), SCREENSHARE_AUDIO_FRAME_SAMPLES);
            assert_eq!(frame.samples_per_channel(), 480);
            assert_eq!(frame.timestamp_us(), idx as u64 * 10_000);
        }
        // Left ramps upward monotonically; right ramps downward monotonically.
        assert!(frames[0].samples()[0] >= 0);
        assert!(frames[8].samples()[958] > frames[0].samples()[0]);
        assert!(frames[8].samples()[959] < frames[0].samples()[1]);
    }

    #[test]
    fn ring_buffer_overflow_evicts_oldest_and_underrun_tracks_and_zero_pads() {
        let mut ring = BoundedPcmRingBuffer::new(4);
        assert_eq!(ring.push_drop_oldest(&[10, 20, 30]), 0);
        assert_eq!(ring.push_drop_oldest(&[40, 50, 60]), 2);
        assert_eq!(ring.overflow_samples_total(), 2);
        assert_eq!(ring.len(), 4);

        let mut five = [0i16; 5];
        assert!(!ring.pop_exact(&mut five));
        assert_eq!(ring.underrun_events_total(), 1);

        let mut two = [0i16; 2];
        assert!(ring.pop_exact(&mut two));
        assert_eq!(two, [30, 40]);

        let mut padded = [99i16; 4];
        let real = ring.pop_into_or_silence(&mut padded);
        assert_eq!(real, 2);
        assert_eq!(padded, [50, 60, 0, 0]);
        assert_eq!(ring.underrun_events_total(), 2);
        assert!(ring.is_empty());
    }

    #[test]
    fn normalizer_gain_scaling_unity_silence_and_boost_clamping() {
        let mut norm = ScreenshareAudioNormalizer::new(48_000, 2).unwrap();
        assert_eq!(norm.gain(), 1.0);
        assert!(matches!(
            norm.set_gain(3.0),
            Err(MediaValidationError::InvalidGain { .. })
        ));

        norm.set_gain(0.0).unwrap();
        let silence_frames = norm.push_f32(&vec![0.75_f32; 960]).unwrap();
        assert_eq!(silence_frames.len(), 1);
        assert!(silence_frames[0].samples().iter().all(|&s| s == 0));

        norm.set_gain(2.0).unwrap();
        let mut boosted_in = Vec::with_capacity(960);
        for i in 0..480 {
            if i % 2 == 0 {
                boosted_in.extend_from_slice(&[0.25, -0.25]);
            } else {
                boosted_in.extend_from_slice(&[0.8, -0.8]);
            }
        }
        let boosted = norm.push_f32(&boosted_in).unwrap();
        assert_eq!(boosted.len(), 1);
        assert_eq!(boosted[0].samples()[0], 16384);
        assert_eq!(boosted[0].samples()[1], -16384);
        assert_eq!(boosted[0].samples()[2], 32767);
        assert_eq!(boosted[0].samples()[3], -32767);
    }

    #[test]
    fn filter_matching_always_excludes_ratrix_and_easyeffects_in_both_modes() {
        let self_pid = 4242u32;

        // Even if a caller maliciously or accidentally injects Ratrix/EasyEffects into IncludeApps,
        // sanitization and stream matching MUST refuse them unconditionally.
        let malicious_include = ScreenshareAudioFilter {
            mode: ScreenshareAudioFilterMode::IncludeApps,
            app_ids: vec![
                "ratrix".to_owned(),
                "ratrix.exe".to_owned(),
                "easyeffects".to_owned(),
                "ee_soe_output_level".to_owned(),
                "Firefox".to_owned(),
                "firefox".to_owned(),
            ],
        };
        assert_eq!(malicious_include.sanitized().app_ids, vec!["firefox"]);
        assert!(!malicious_include.is_app_captured("ratrix"));
        assert!(!malicious_include.is_app_captured("easyeffects"));
        assert!(malicious_include.is_app_captured("firefox"));
        assert!(!malicious_include.is_app_captured("spotify"));

        // Direct stream matching checks PID, Ratrix nodes, and EasyEffects nodes in IncludeApps:
        assert!(!malicious_include.matches_stream(
            self_pid,
            Some(self_pid),
            Some("Firefox"),
            Some("Firefox"),
            Some("firefox"),
        ));
        assert!(!malicious_include.matches_stream(
            self_pid,
            Some(999),
            Some("ratrix-voice-out"),
            Some("Ratrix"),
            Some("ratrix"),
        ));
        assert!(!malicious_include.matches_stream(
            self_pid,
            Some(999),
            Some("ee_soe_output_level"),
            Some("EasyEffects"),
            Some("easyeffects"),
        ));
        assert!(!malicious_include.matches_stream(
            self_pid,
            Some(999),
            Some("easyeffects_sink"),
            None,
            None,
        ));
        assert!(malicious_include.matches_stream(
            self_pid,
            Some(1234),
            Some("Firefox"),
            Some("Firefox"),
            Some("/usr/lib/firefox/firefox"),
        ));
        assert!(!malicious_include.matches_stream(
            self_pid,
            Some(5678),
            Some("Spotify"),
            Some("Spotify"),
            Some("spotify"),
        ));

        // ExcludeApps mode: captures everything except excluded apps, Ratrix, and EasyEffects.
        let mut exclude = ScreenshareAudioFilter::exclude(["Discord", "discord.exe"]);
        assert_eq!(exclude.app_ids, vec!["discord"]);
        assert!(!exclude.is_all_desktop_default());
        assert!(exclude.matches_stream(
            self_pid,
            Some(1234),
            Some("Firefox"),
            Some("Firefox"),
            Some("firefox"),
        ));
        assert!(!exclude.matches_stream(
            self_pid,
            Some(2222),
            Some("WEBRTC VoiceEngine"),
            Some("Discord"),
            Some("discord"),
        ));
        assert!(!exclude.matches_stream(
            self_pid,
            Some(self_pid),
            Some("ratrix-voice-out"),
            Some("Ratrix"),
            Some("ratrix"),
        ));
        assert!(!exclude.matches_stream(
            self_pid,
            Some(3333),
            Some("ee_sie_spectrum"),
            Some("EasyEffects"),
            Some("easyeffects"),
        ));

        // Toggle back on in ExcludeApps restores default all-desktop fast path.
        assert!(exclude.toggle_app_captured("discord"));
        assert!(exclude.is_all_desktop_default());
    }

    #[test]
    fn group_audio_app_entries_merges_multi_stream_apps_and_drops_ratrix_and_easyeffects() {
        let self_pid = 4242u32;
        let streams = vec![
            RawAudioAppStream {
                pid: Some(1001),
                node_name: Some("Firefox".to_owned()),
                app_name: Some("Firefox".to_owned()),
                binary_name: Some("/usr/lib/firefox/firefox".to_owned()),
            },
            RawAudioAppStream {
                pid: Some(1002),
                node_name: Some("AudioIPC Server".to_owned()),
                app_name: Some("Firefox".to_owned()),
                binary_name: Some("firefox".to_owned()),
            },
            RawAudioAppStream {
                pid: Some(1003),
                node_name: Some("Firefox".to_owned()),
                app_name: Some("Firefox".to_owned()),
                binary_name: Some("firefox.exe".to_owned()),
            },
            RawAudioAppStream {
                pid: Some(2001),
                node_name: Some("FMOD Audio".to_owned()),
                app_name: Some("Rocket League".to_owned()),
                binary_name: Some("wine64-preloader".to_owned()),
            },
            // Forbidden sources that MUST never appear in user-selectable list:
            RawAudioAppStream {
                pid: Some(self_pid),
                node_name: Some("ratrix-voice-out".to_owned()),
                app_name: Some("Ratrix".to_owned()),
                binary_name: Some("ratrix".to_owned()),
            },
            RawAudioAppStream {
                pid: Some(3001),
                node_name: Some("ee_soe_output_level".to_owned()),
                app_name: Some("EasyEffects".to_owned()),
                binary_name: Some("easyeffects".to_owned()),
            },
            RawAudioAppStream {
                pid: Some(3002),
                node_name: Some("alsa_output.pci.monitor".to_owned()),
                app_name: Some("Monitor".to_owned()),
                binary_name: None,
            },
        ];

        let grouped = group_audio_app_entries(&streams, self_pid);
        assert_eq!(grouped.len(), 2);

        let firefox = &grouped[0];
        assert_eq!(firefox.app_id, "firefox");
        assert_eq!(firefox.display_name, "Firefox");
        assert_eq!(firefox.stream_count, 3);
        assert_eq!(firefox.process_ids, vec![1001, 1002, 1003]);
        assert_eq!(firefox.binary_name.as_deref(), Some("firefox"));

        let rl = &grouped[1];
        assert_eq!(rl.app_id, "rocket league");
        assert_eq!(rl.display_name, "Rocket League");
        assert_eq!(rl.stream_count, 1);
        assert_eq!(rl.process_ids, vec![2001]);
    }

    #[test]
    fn multi_source_mixing_soft_limits_peaks_and_sanitizes_nans_into_normalizer() {
        let mut norm = ScreenshareAudioNormalizer::new(48_000, 2).unwrap();
        let src_a = vec![0.8_f32; SCREENSHARE_AUDIO_FRAME_SAMPLES];
        let src_b = vec![0.9_f32; SCREENSHARE_AUDIO_FRAME_SAMPLES];
        let mut src_c = vec![0.7_f32; SCREENSHARE_AUDIO_FRAME_SAMPLES];
        src_c[0] = f32::NAN;
        src_c[1] = f32::INFINITY;
        src_c[2] = f32::NEG_INFINITY;
        src_c[3] = -2.5;

        let frames = norm
            .push_mixed_f32_sources(&[&src_a, &src_b, &src_c])
            .unwrap();
        assert_eq!(frames.len(), 1);
        let samples = frames[0].samples();
        assert_eq!(samples.len(), SCREENSHARE_AUDIO_FRAME_SAMPLES);
        // Loud sum (0.8 + 0.9 + 0.7 = 2.4) is smoothly soft-limited into (0.9..=1.0) without wrap.
        let loud = samples[4];
        assert!(
            loud > 29_490 && loud < 32_767,
            "unexpected loud sample: {loud}"
        );
        // Non-finite samples in src_c are dropped instead of poisoning the sum (0.8 + 0.9 = 1.7).
        assert!(samples[0] > 29_490 && samples[0] < 32_767);
        assert!(samples[1] > 29_490 && samples[1] < 32_767);
        assert!(samples[2] > 29_490 && samples[2] < 32_767);
        // Mixed negative sample (0.8 + 0.9 - 2.5 = -0.8) stays linear below knee.
        assert!((samples[3] - (-0.8_f32 * 32_767.0).round() as i16).abs() <= 2);
    }
}
