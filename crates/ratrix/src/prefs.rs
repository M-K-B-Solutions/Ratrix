//! Persisted RTC, Voice, and Graphics preferences (`<store_dir>/rtc_prefs.json`) plus
//! single-threaded startup UI GPU selection for Linux (Vulkan `GPUI_DEVICE_ID`) and
//! Windows (`HKCU\Software\Microsoft\DirectX\UserGpuPreferences`).

use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    fs,
    path::{Path, PathBuf},
};

use ratrix_core::{sanitize_room_drafts, RoomDraft, SelectableUserStatus};
use ratrix_media::{
    sanitize_cue_sounds_volume, EncoderBackend, GpuClass, HardwareCapabilities,
    ScreenshareAudioFilter, VideoCodec, DEFAULT_CUE_SOUNDS_VOLUME,
    DEFAULT_SOUNDBOARD_MASTER_VOLUME,
};
use ratrix_rtc::{
    canonical_participant_volume_key, sanitize_participant_gain, AudioTrackRole,
    ParticipantVolumeOverride, VoiceInputMode, VoiceProfile, DEFAULT_PARTICIPANT_VOLUME,
    MAX_PARTICIPANT_VOLUME_OVERRIDES,
};
pub use ratrix_ui::QuickShareDefaults;
use ratrix_ui::{KeybindAction, KeybindingsConfig};
use serde::{Deserialize, Serialize};

const RTC_PREFS_FILENAME: &str = "rtc_prefs.json";
const RTC_PREFS_TMP_FILENAME: &str = "rtc_prefs.json.tmp";

/// Maximum persisted per-user volume overrides retained in `rtc_prefs.json`.
pub const MAX_PERSISTED_PARTICIPANT_VOLUMES: usize = MAX_PARTICIPANT_VOLUME_OVERRIDES;

#[cfg(target_os = "linux")]
const LINUX_DRM_CLASS_DIR: &str = "/sys/class/drm";

fn default_soundboard_master_volume() -> f32 {
    DEFAULT_SOUNDBOARD_MASTER_VOLUME
}

fn default_cue_sounds_volume() -> f32 {
    DEFAULT_CUE_SOUNDS_VOLUME
}

fn default_participant_gain() -> f32 {
    DEFAULT_PARTICIPANT_VOLUME
}

fn default_auto_check_updates() -> bool {
    true
}

fn default_minimize_to_tray_on_close() -> bool {
    true
}

fn default_noise_suppression_enabled() -> bool {
    true
}

fn default_voice_profile() -> VoiceProfile {
    VoiceProfile::Balanced
}

fn default_auto_watch_screenshares() -> bool {
    true
}

fn default_true() -> bool {
    true
}

fn default_mic_input_gain() -> f32 {
    ratrix_rtc::DEFAULT_MIC_INPUT_GAIN
}

fn empty_keybindings_for_upgrade() -> KeybindingsConfig {
    KeybindingsConfig {
        bindings: BTreeMap::new(),
        global_enabled: BTreeSet::new(),
    }
}

/// Persisted per-user Voice & ScreenshareAudio gain and local-mute state.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PersistedParticipantVolume {
    #[serde(default = "default_participant_gain")]
    pub voice_gain: f32,
    #[serde(default)]
    pub voice_muted: bool,
    #[serde(default = "default_participant_gain")]
    pub screenshare_gain: f32,
    #[serde(default)]
    pub screenshare_muted: bool,
}

impl Default for PersistedParticipantVolume {
    fn default() -> Self {
        Self {
            voice_gain: DEFAULT_PARTICIPANT_VOLUME,
            voice_muted: false,
            screenshare_gain: DEFAULT_PARTICIPANT_VOLUME,
            screenshare_muted: false,
        }
    }
}

impl PersistedParticipantVolume {
    #[inline]
    pub fn sanitized(self) -> Self {
        Self {
            voice_gain: sanitize_participant_gain(self.voice_gain),
            voice_muted: self.voice_muted,
            screenshare_gain: sanitize_participant_gain(self.screenshare_gain),
            screenshare_muted: self.screenshare_muted,
        }
    }

    #[inline]
    pub fn is_default(&self) -> bool {
        self.to_rtc_override().is_default()
    }

    #[inline]
    pub fn to_rtc_override(self) -> ParticipantVolumeOverride {
        ParticipantVolumeOverride {
            voice_gain: self.voice_gain,
            voice_muted: self.voice_muted,
            screenshare_gain: self.screenshare_gain,
            screenshare_muted: self.screenshare_muted,
        }
        .sanitized()
    }

    #[inline]
    pub fn from_rtc_override(ov: ParticipantVolumeOverride) -> Self {
        let clean = ov.sanitized();
        Self {
            voice_gain: clean.voice_gain,
            voice_muted: clean.voice_muted,
            screenshare_gain: clean.screenshare_gain,
            screenshare_muted: clean.screenshare_muted,
        }
    }
}

/// Persisted user preferences for UI GPU renderer, default screenshare encoder, and voice DSP.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersistedRtcPrefs {
    #[serde(default)]
    pub selected_ui_gpu_id: Option<String>,
    #[serde(default)]
    pub selected_ui_gpu_device_id: Option<u32>,
    #[serde(default)]
    pub selected_ui_gpu_class: Option<GpuClass>,
    #[serde(default)]
    pub gpu_prompt_completed: bool,
    #[serde(default)]
    pub default_encoder_backend: Option<EncoderBackend>,
    #[serde(default)]
    pub default_screenshare_codec: Option<VideoCodec>,
    #[serde(default = "default_voice_profile")]
    pub voice_profile: VoiceProfile,
    #[serde(default)]
    pub voice_profile_balanced_default_migrated: bool,
    #[serde(default)]
    pub voice_input_mode: VoiceInputMode,
    #[serde(default = "default_true")]
    pub voice_auto_sensitivity: bool,
    #[serde(default)]
    pub ptt_preferred_trigger: Option<String>,
    #[serde(default)]
    pub selected_audio_input: Option<String>,
    #[serde(default)]
    pub selected_audio_output: Option<String>,
    #[serde(default = "default_soundboard_master_volume")]
    pub soundboard_master_volume: f32,
    #[serde(default)]
    pub soundboard_muted_users: BTreeSet<String>,
    #[serde(default)]
    pub participant_volumes: BTreeMap<String, PersistedParticipantVolume>,
    #[serde(default)]
    pub room_drafts: BTreeMap<String, RoomDraft>,
    #[serde(default = "default_auto_check_updates")]
    pub auto_check_updates: bool,
    #[serde(default)]
    pub last_seen_whats_new_version: Option<String>,
    #[serde(default = "default_minimize_to_tray_on_close")]
    pub minimize_to_tray_on_close: bool,
    #[serde(default)]
    pub minimize_to_tray_default_on_migrated: bool,
    #[serde(default = "default_noise_suppression_enabled")]
    pub noise_suppression_enabled: bool,
    #[serde(default)]
    pub noise_suppression_default_on_migrated: bool,
    #[serde(default = "default_mic_input_gain")]
    pub mic_input_gain: f32,
    #[serde(default = "default_auto_watch_screenshares")]
    pub auto_watch_screenshares: bool,
    /// Last-used per-app screenshare audio filter (`ExcludeApps` / `IncludeApps`).
    #[serde(default)]
    pub screenshare_audio_filter: ScreenshareAudioFilter,
    #[serde(default = "default_cue_sounds_volume")]
    pub cue_sounds_volume: f32,
    #[serde(default = "default_true")]
    pub cue_join_leave_enabled: bool,
    #[serde(default = "default_true")]
    pub cue_mute_deafen_enabled: bool,
    #[serde(default = "default_true")]
    pub cue_ringtone_enabled: bool,
    /// Lightweight local pre-sync fallback for profile status; always overwritten by server
    /// `dev.ratrix.presence` account data once synced.
    #[serde(default)]
    pub last_user_status: SelectableUserStatus,
    /// Configurable in-app keybindings registry (`v0.5.0` M3 Slice 3A).
    #[serde(default = "empty_keybindings_for_upgrade")]
    pub keybindings: KeybindingsConfig,
    /// Defaults for direct one-keybind entire-screen sharing (`Toggle Screenshare`).
    #[serde(default)]
    pub quick_share: QuickShareDefaults,
}

impl Default for PersistedRtcPrefs {
    fn default() -> Self {
        Self {
            selected_ui_gpu_id: None,
            selected_ui_gpu_device_id: None,
            selected_ui_gpu_class: None,
            gpu_prompt_completed: false,
            default_encoder_backend: None,
            default_screenshare_codec: None,
            voice_profile: VoiceProfile::default(),
            voice_profile_balanced_default_migrated: true,
            voice_input_mode: VoiceInputMode::default(),
            voice_auto_sensitivity: true,
            ptt_preferred_trigger: None,
            selected_audio_input: None,
            selected_audio_output: None,
            soundboard_master_volume: DEFAULT_SOUNDBOARD_MASTER_VOLUME,
            soundboard_muted_users: BTreeSet::new(),
            participant_volumes: BTreeMap::new(),
            room_drafts: BTreeMap::new(),
            auto_check_updates: true,
            last_seen_whats_new_version: None,
            minimize_to_tray_on_close: true,
            minimize_to_tray_default_on_migrated: true,
            noise_suppression_enabled: true,
            noise_suppression_default_on_migrated: true,
            mic_input_gain: ratrix_rtc::DEFAULT_MIC_INPUT_GAIN,
            auto_watch_screenshares: true,
            screenshare_audio_filter: ScreenshareAudioFilter::default(),
            cue_sounds_volume: DEFAULT_CUE_SOUNDS_VOLUME,
            cue_join_leave_enabled: true,
            cue_mute_deafen_enabled: true,
            cue_ringtone_enabled: true,
            last_user_status: SelectableUserStatus::Online,
            keybindings: KeybindingsConfig::default(),
            quick_share: QuickShareDefaults::default(),
        }
    }
}

impl PersistedRtcPrefs {
    /// Normalizes keys, clamps out-of-range gains, prunes default entries, and enforces the 512-entry cap.
    pub fn sanitize_participant_volumes(&mut self) {
        let mut cleaned = BTreeMap::new();
        for (raw_key, entry) in std::mem::take(&mut self.participant_volumes) {
            let key = canonical_participant_volume_key(&raw_key);
            if key.is_empty() {
                continue;
            }
            let sanitized = entry.sanitized();
            if sanitized.is_default() {
                continue;
            }
            cleaned.insert(key, sanitized);
        }
        while cleaned.len() > MAX_PERSISTED_PARTICIPANT_VOLUMES {
            if let Some(first_key) = cleaned.keys().next().cloned() {
                cleaned.remove(&first_key);
            } else {
                break;
            }
        }
        self.participant_volumes = cleaned;
    }

    /// Exports persisted overrides for hydration into `RtcActor`.
    pub fn rtc_volume_overrides(&self) -> HashMap<String, ParticipantVolumeOverride> {
        self.participant_volumes
            .iter()
            .map(|(k, v)| (k.clone(), v.to_rtc_override()))
            .collect()
    }

    /// Updates a participant's stream gain and prunes the entry if it returns to defaults.
    pub fn update_participant_stream_volume(
        &mut self,
        participant_or_user_id: &str,
        stream: AudioTrackRole,
        gain: f32,
    ) -> bool {
        self.mutate_participant_volume(participant_or_user_id, |ov| {
            ov.set_gain(stream, gain);
        })
    }

    /// Updates a participant's stream local-mute state and prunes the entry if it returns to defaults.
    pub fn update_participant_stream_muted(
        &mut self,
        participant_or_user_id: &str,
        stream: AudioTrackRole,
        muted: bool,
    ) -> bool {
        self.mutate_participant_volume(participant_or_user_id, |ov| {
            ov.set_muted(stream, muted);
        })
    }

    /// Removes any saved volume overrides for `participant_or_user_id`.
    pub fn reset_participant_volumes(&mut self, participant_or_user_id: &str) -> bool {
        let key = canonical_participant_volume_key(participant_or_user_id);
        if key.is_empty() {
            return false;
        }
        let mut removed = self.participant_volumes.remove(&key).is_some();
        if key != participant_or_user_id {
            removed |= self
                .participant_volumes
                .remove(participant_or_user_id)
                .is_some();
        }
        removed
    }

    fn mutate_participant_volume<F>(&mut self, participant_or_user_id: &str, mutate: F) -> bool
    where
        F: FnOnce(&mut ParticipantVolumeOverride),
    {
        let key = canonical_participant_volume_key(participant_or_user_id);
        if key.is_empty() {
            return false;
        }
        let mut ov = self
            .participant_volumes
            .get(&key)
            .map(|e| e.to_rtc_override())
            .unwrap_or_default();
        mutate(&mut ov);
        let ov = ov.sanitized();

        if ov.is_default() {
            self.participant_volumes.remove(&key).is_some()
        } else {
            if !self.participant_volumes.contains_key(&key)
                && self.participant_volumes.len() >= MAX_PERSISTED_PARTICIPANT_VOLUMES
            {
                if let Some(first_key) = self.participant_volumes.keys().next().cloned() {
                    self.participant_volumes.remove(&first_key);
                }
            }
            let persisted = PersistedParticipantVolume::from_rtc_override(ov);
            let prev = self.participant_volumes.insert(key, persisted);
            prev != Some(persisted)
        }
    }

    /// Normalizes, prunes empty entries, truncates oversized bodies, and enforces the 256-room cap.
    pub fn sanitize_room_drafts(&mut self) {
        let taken = std::mem::take(&mut self.room_drafts);
        self.room_drafts = sanitize_room_drafts(taken);
    }

    /// Replaces persisted room drafts with a sanitized map; returns `true` if anything changed.
    pub fn replace_room_drafts(&mut self, drafts: BTreeMap<String, RoomDraft>) -> bool {
        let cleaned = sanitize_room_drafts(drafts);
        if self.room_drafts == cleaned {
            return false;
        }
        self.room_drafts = cleaned;
        true
    }

    /// One-time v0.4.1 migration: enables Minimize to Tray by default for installs whose
    /// `rtc_prefs.json` predates `minimize_to_tray_default_on_migrated`, without fighting
    /// users who explicitly disable it again afterwards.
    pub fn migrate_minimize_to_tray_default(&mut self) -> bool {
        if self.minimize_to_tray_default_on_migrated {
            return false;
        }
        self.minimize_to_tray_on_close = true;
        self.minimize_to_tray_default_on_migrated = true;
        true
    }

    /// One-time v0.4.2 migration: enables built-in pure-Rust RNNoise (`nnnoiseless`) by default
    /// for installs whose `rtc_prefs.json` predates `noise_suppression_default_on_migrated`,
    /// preserving explicit opt-outs afterwards.
    pub fn migrate_noise_suppression_default(&mut self) -> bool {
        if self.noise_suppression_default_on_migrated {
            return false;
        }
        self.noise_suppression_enabled = true;
        self.noise_suppression_default_on_migrated = true;
        true
    }

    /// One-time v0.4.6 migration: switches `voice_profile` to `Balanced` (live WebRTC AEC3 ON)
    /// once for installs whose `rtc_prefs.json` predates `voice_profile_balanced_default_migrated`,
    /// preserving any subsequent switch back to `StudioPure`.
    pub fn migrate_voice_profile_balanced_default(&mut self) -> bool {
        if self.voice_profile_balanced_default_migrated {
            return false;
        }
        self.voice_profile = VoiceProfile::Balanced;
        self.voice_profile_balanced_default_migrated = true;
        true
    }

    /// Clamps persisted `mic_input_gain` into `[0.5, 4.0]` (non-finite -> `1.0`).
    pub fn sanitize_mic_input_gain(&mut self) {
        self.mic_input_gain = ratrix_rtc::validate_mic_input_gain(self.mic_input_gain);
    }

    /// Clamps persisted `cue_sounds_volume` into `[0.0, 1.0]` (non-finite -> `0.8`).
    pub fn sanitize_cue_sounds_volume(&mut self) {
        self.cue_sounds_volume = sanitize_cue_sounds_volume(self.cue_sounds_volume);
    }

    /// Reconciles `voice_auto_sensitivity` with `VoiceInputMode::VoiceActivity::auto_sensitivity`
    /// so legacy or partially populated JSON files behave consistently.
    pub fn reconcile_voice_auto_sensitivity(&mut self) {
        if let VoiceInputMode::VoiceActivity {
            ref mut auto_sensitivity,
            ..
        } = self.voice_input_mode
        {
            if !self.voice_auto_sensitivity || !*auto_sensitivity {
                self.voice_auto_sensitivity = false;
                *auto_sensitivity = false;
            }
        }
    }

    /// Reconciles `keybindings` by merging newly added default actions while preserving
    /// explicitly unbound actions, and mirrors `ptt_preferred_trigger` into `PushToTalk`
    /// when upgrading legacy prefs that did not yet specify a `push_to_talk` entry.
    pub fn sanitize_keybindings(&mut self) {
        let missing_ptt_entry = !self
            .keybindings
            .bindings
            .contains_key(&KeybindAction::PushToTalk);
        self.keybindings.merge_missing_defaults();
        if missing_ptt_entry && self.ptt_preferred_trigger.is_some() {
            self.keybindings
                .sync_ptt_trigger(self.ptt_preferred_trigger.as_deref());
        }
    }

    /// Resets audio input/output devices, voice profile/mode, PTT shortcut, noise suppression,
    /// mic input gain, and soundboard master volume back to defaults while preserving GPU/encoder
    /// prefs, `room_drafts`, and per-user mixer overrides/mutes.
    pub fn reset_audio_defaults(&mut self) {
        self.voice_profile = VoiceProfile::Balanced;
        self.voice_profile_balanced_default_migrated = true;
        self.voice_input_mode = VoiceInputMode::default();
        self.voice_auto_sensitivity = true;
        self.ptt_preferred_trigger = None;
        self.keybindings.clear_binding(KeybindAction::PushToTalk);
        self.selected_audio_input = None;
        self.selected_audio_output = None;
        self.noise_suppression_enabled = true;
        self.noise_suppression_default_on_migrated = true;
        self.mic_input_gain = ratrix_rtc::DEFAULT_MIC_INPUT_GAIN;
        self.soundboard_master_volume = DEFAULT_SOUNDBOARD_MASTER_VOLUME;
        self.cue_sounds_volume = DEFAULT_CUE_SOUNDS_VOLUME;
        self.cue_join_leave_enabled = true;
        self.cue_mute_deafen_enabled = true;
        self.cue_ringtone_enabled = true;
    }
}

/// Resolves the canonical preferences path inside `store_dir`.
#[inline]
pub fn rtc_prefs_path(store_dir: &Path) -> PathBuf {
    store_dir.join(RTC_PREFS_FILENAME)
}

/// Returns `true` when `store_dir` already contains persisted install state
/// (`rtc_prefs.json` or `ratrix_session.enc`) before first-boot defaults are written.
#[inline]
pub fn has_existing_install_state(store_dir: &Path) -> bool {
    rtc_prefs_path(store_dir).is_file() || store_dir.join("ratrix_session.enc").is_file()
}

/// Loads persisted preferences from `<store_dir>/rtc_prefs.json`, returning defaults if absent or invalid.
pub fn load_rtc_prefs(store_dir: &Path) -> PersistedRtcPrefs {
    let path = rtc_prefs_path(store_dir);
    let Ok(bytes) = fs::read(&path) else {
        return PersistedRtcPrefs::default();
    };
    match serde_json::from_slice::<PersistedRtcPrefs>(&bytes) {
        Ok(mut prefs) => {
            prefs.sanitize_participant_volumes();
            prefs.sanitize_room_drafts();
            prefs.sanitize_mic_input_gain();
            prefs.sanitize_cue_sounds_volume();
            prefs.screenshare_audio_filter.sanitize_in_place();
            prefs.reconcile_voice_auto_sensitivity();
            prefs.sanitize_keybindings();
            prefs.quick_share.sanitize_in_place();
            let migrated_tray = prefs.migrate_minimize_to_tray_default();
            let migrated_ns = prefs.migrate_noise_suppression_default();
            let migrated_vp = prefs.migrate_voice_profile_balanced_default();
            if migrated_tray || migrated_ns || migrated_vp {
                if let Err(err) = save_rtc_prefs(store_dir, &prefs) {
                    tracing::warn!(%err, path = %path.display(), "Failed persisting default migration");
                }
            }
            prefs
        }
        Err(err) => {
            tracing::warn!(%err, path = %path.display(), "Failed parsing rtc_prefs.json; using defaults");
            PersistedRtcPrefs::default()
        }
    }
}

/// Atomically persists preferences to `<store_dir>/rtc_prefs.json` via write-temp + rename.
pub fn save_rtc_prefs(store_dir: &Path, prefs: &PersistedRtcPrefs) -> Result<(), String> {
    fs::create_dir_all(store_dir)
        .map_err(|e| format!("failed creating store dir {}: {e}", store_dir.display()))?;
    let json = serde_json::to_vec_pretty(prefs)
        .map_err(|e| format!("failed serializing rtc_prefs.json: {e}"))?;
    let tmp_path = store_dir.join(RTC_PREFS_TMP_FILENAME);
    let final_path = rtc_prefs_path(store_dir);
    fs::write(&tmp_path, &json)
        .map_err(|e| format!("failed writing {}: {e}", tmp_path.display()))?;
    fs::rename(&tmp_path, &final_path)
        .map_err(|e| format!("failed replacing {}: {e}", final_path.display()))?;
    Ok(())
}

/// Pure-Rust `/sys/class/drm` PCI device ID reader (zero Vulkan / C / FFI calls).
///
/// Inspects `card*/device/device` entries under `drm_root` so Linux startup GPU validation
/// executes before `PlatformHardwareProbe::probe()` loads `libvulkan.so.1` or spawns threads.
#[cfg(any(target_os = "linux", test))]
pub fn read_drm_pci_device_ids_in(drm_root: &Path) -> Vec<u32> {
    let mut ids = Vec::new();
    let Ok(entries) = fs::read_dir(drm_root) else {
        return ids;
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("card") || name.contains('-') {
            continue;
        }
        let dev_file = entry.path().join("device").join("device");
        if let Some(dev_id) = read_hex_u32(&dev_file) {
            if !ids.contains(&dev_id) {
                ids.push(dev_id);
            }
        }
    }
    ids.sort_unstable();
    ids
}

#[cfg(any(target_os = "linux", test))]
fn read_hex_u32(path: &Path) -> Option<u32> {
    let raw = fs::read_to_string(path).ok()?;
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u32::from_str_radix(hex, 16).ok()
}

/// Validates a persisted PCI device ID against live `/sys/class/drm` adapters.
#[cfg(any(target_os = "linux", test))]
#[inline]
pub fn resolve_linux_startup_device_id(
    prefs: &PersistedRtcPrefs,
    live_device_ids: &[u32],
) -> Option<u32> {
    let dev_id = prefs.selected_ui_gpu_device_id?;
    if !(1..=0xFFFF).contains(&dev_id) {
        return None;
    }
    live_device_ids.contains(&dev_id).then_some(dev_id)
}

/// Formats a 16-bit PCI device ID into the 4-digit hex literal expected by GPUI's `GPUI_DEVICE_ID`.
#[cfg(any(target_os = "linux", test))]
#[inline]
pub fn format_gpui_device_id(device_id: u32) -> Option<String> {
    (1..=0xFFFF)
        .contains(&device_id)
        .then(|| format!("0x{device_id:04x}"))
}

/// Maps a Ratrix [`GpuClass`] to Windows `HKCU\Software\Microsoft\DirectX\UserGpuPreferences` data.
#[cfg(any(target_os = "windows", test))]
#[inline]
pub const fn windows_gpu_preference_value(class: Option<GpuClass>) -> &'static str {
    match class {
        Some(GpuClass::Integrated) => "GpuPreference=1;",
        Some(GpuClass::Discrete) => "GpuPreference=2;",
        Some(GpuClass::Other) | None => "GpuPreference=0;",
    }
}

/// Applies the persisted startup UI GPU preference strictly single-threaded BEFORE
/// `PlatformHardwareProbe::probe()` or Tokio runtime creation.
///
/// Returns the validated Linux PCI device ID applied via `GPUI_DEVICE_ID` (if any).
pub fn apply_pre_probe_startup_gpu_preference(prefs: &PersistedRtcPrefs) -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        if std::env::var_os("GPUI_DEVICE_ID").is_some() {
            tracing::debug!("Respecting explicit GPUI_DEVICE_ID from process environment");
            return std::env::var("GPUI_DEVICE_ID")
                .ok()
                .and_then(|raw| parse_hex_device_id(&raw));
        }

        if let Some(legacy_raw) = std::env::var_os("ZED_DEVICE_ID") {
            let parsed = legacy_raw.to_str().and_then(parse_hex_device_id);
            if let Some(dev_id) = parsed {
                if let Some(hex) = format_gpui_device_id(dev_id) {
                    // SAFETY-INVARIANT: `main()` calls this strictly before spawning Tokio or loading Vulkan.
                    std::env::set_var("GPUI_DEVICE_ID", &hex);
                }
            }
            tracing::debug!("Respecting legacy ZED_DEVICE_ID from process environment");
            return parsed;
        }

        let live_ids = read_drm_pci_device_ids_in(Path::new(LINUX_DRM_CLASS_DIR));
        let Some(dev_id) = resolve_linux_startup_device_id(prefs, &live_ids) else {
            if prefs.selected_ui_gpu_device_id.is_some() {
                tracing::warn!(
                    saved_device_id = ?prefs.selected_ui_gpu_device_id,
                    "Saved UI GPU PCI device ID not present in /sys/class/drm; falling back to default GPU"
                );
            }
            return None;
        };

        if let Some(hex) = format_gpui_device_id(dev_id) {
            // SAFETY-INVARIANT: `main()` calls this strictly before spawning Tokio or loading Vulkan.
            std::env::set_var("GPUI_DEVICE_ID", &hex);
            tracing::info!(gpui_device_id = %hex, "Applied persisted Linux UI GPU preference");
            return Some(dev_id);
        }
        None
    }

    #[cfg(target_os = "windows")]
    {
        if prefs.selected_ui_gpu_id.is_some() {
            persist_windows_gpu_preference(prefs.selected_ui_gpu_class);
        }
        prefs.selected_ui_gpu_device_id
    }
}

/// Applies runtime OS-level GPU preference updates (on Windows updates DXGI registry for next launch).
pub fn persist_os_gpu_preference_on_save(class: Option<GpuClass>) {
    #[cfg(target_os = "linux")]
    {
        let _ = class;
    }

    #[cfg(target_os = "windows")]
    {
        persist_windows_gpu_preference(class);
    }
}

#[cfg(target_os = "windows")]
fn persist_windows_gpu_preference(class: Option<GpuClass>) {
    let Ok(exe_path) = std::env::current_exe() else {
        return;
    };
    let exe_str = exe_path.to_string_lossy().into_owned();
    let value = windows_gpu_preference_value(class);

    let hkcu = winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER);
    match hkcu.create_subkey(r"Software\Microsoft\DirectX\UserGpuPreferences") {
        Ok((key, _)) => {
            if let Err(err) = key.set_value(&exe_str, &value) {
                tracing::warn!(%err, "Failed writing Windows UserGpuPreferences registry value");
            } else {
                tracing::info!(exe = %exe_str, pref = %value, "Persisted Windows DXGI UI GPU preference");
            }
        }
        Err(err) => {
            tracing::warn!(%err, "Failed opening Windows UserGpuPreferences registry key");
        }
    }
}

#[cfg(target_os = "linux")]
fn parse_hex_device_id(raw: &str) -> Option<u32> {
    let trimmed = raw.trim();
    let hex = trimmed
        .strip_prefix("0x")
        .or_else(|| trimmed.strip_prefix("0X"))
        .unwrap_or(trimmed);
    u32::from_str_radix(hex, 16)
        .ok()
        .filter(|id| (1..=0xFFFF).contains(id))
}

/// Resolves which `GpuInfo::id` is actually active for this process after hardware probing.
pub fn resolve_active_startup_gpu_id(
    prefs: &PersistedRtcPrefs,
    caps: &HardwareCapabilities,
    applied_dev_id: Option<u32>,
) -> Option<String> {
    if let Some(id) = prefs.selected_ui_gpu_id.as_deref() {
        if caps.gpus.iter().any(|g| g.id == id) {
            return Some(id.to_owned());
        }
    }
    if let Some(dev_id) = applied_dev_id {
        if let Some(found) = caps.gpus.iter().find(|g| g.device_id == dev_id) {
            return Some(found.id.clone());
        }
    }
    None
}

/// Coerces persisted screenshare codec and encoder backend preferences against the host's
/// reconciled hardware/runtime capabilities (e.g. coercing persisted `AV1` on a GTX 1650 SUPER
/// back to `H.264`, or clearing an unavailable hardware backend back to Auto).
pub fn coerce_persisted_prefs_for_hardware(
    prefs: &mut PersistedRtcPrefs,
    caps: &HardwareCapabilities,
) -> bool {
    let mut changed = false;

    if let Some(codec) = prefs.default_screenshare_codec {
        if !caps.is_codec_selectable(codec) {
            let fallback = caps
                .selectable_screenshare_codecs()
                .into_iter()
                .next()
                .unwrap_or(VideoCodec::H264);
            prefs.default_screenshare_codec = Some(fallback);
            changed = true;
        }
    }

    if let Some(backend) = prefs.default_encoder_backend {
        let backend_available = caps
            .available_encoders()
            .iter()
            .any(|e| e.backend == backend);
        if !backend_available {
            prefs.default_encoder_backend = None;
            changed = true;
        }
    }

    if let Some(qs_codec) = prefs.quick_share.codec {
        let core_codec = match qs_codec {
            ratrix_ui::UiVideoCodec::H264 => VideoCodec::H264,
            ratrix_ui::UiVideoCodec::Vp8 => VideoCodec::Vp8,
            ratrix_ui::UiVideoCodec::Vp9 => VideoCodec::Vp9,
            ratrix_ui::UiVideoCodec::Av1 => VideoCodec::Av1,
        };
        if !caps.is_codec_selectable(core_codec) {
            prefs.quick_share.codec = None;
            changed = true;
        }
    }

    if let Some(qs_backend) = prefs.quick_share.encoder_backend {
        let core_backend = match qs_backend {
            ratrix_ui::UiEncoderBackend::Nvenc => EncoderBackend::Nvenc,
            ratrix_ui::UiEncoderBackend::Vaapi => EncoderBackend::Vaapi,
            ratrix_ui::UiEncoderBackend::MediaFoundation => EncoderBackend::MediaFoundation,
            ratrix_ui::UiEncoderBackend::Software => EncoderBackend::Software,
        };
        let backend_available = caps
            .available_encoders()
            .iter()
            .any(|e| e.backend == core_backend);
        if !backend_available {
            prefs.quick_share.encoder_backend = None;
            changed = true;
        }
    }

    changed
}

#[cfg(test)]
mod tests {
    use ratrix_core::RoomDraft;
    use ratrix_media::{GpuInfo, GpuVendor};
    use tempfile::TempDir;

    use super::*;

    #[test]
    fn atomic_prefs_roundtrip_and_corrupt_fallback() {
        let dir = TempDir::new().expect("tempdir");

        // Missing file -> defaults
        let def = load_rtc_prefs(dir.path());
        assert_eq!(def, PersistedRtcPrefs::default());

        let saved = PersistedRtcPrefs {
            selected_ui_gpu_id: Some("vk-0-8086:9a49".to_owned()),
            selected_ui_gpu_device_id: Some(0x9a49),
            selected_ui_gpu_class: Some(GpuClass::Integrated),
            gpu_prompt_completed: true,
            default_encoder_backend: Some(EncoderBackend::Vaapi),
            default_screenshare_codec: Some(VideoCodec::H264),
            voice_profile: VoiceProfile::Balanced,
            voice_profile_balanced_default_migrated: true,
            voice_input_mode: VoiceInputMode::PushToTalk {
                release_delay_ms: 150,
            },
            voice_auto_sensitivity: false,
            ptt_preferred_trigger: Some("F13".to_owned()),
            selected_audio_input: Some("USB Studio Mic".to_owned()),
            selected_audio_output: Some("Studio Headphones".to_owned()),
            soundboard_master_volume: 0.65,
            soundboard_muted_users: BTreeSet::from(["@spam:example.org".to_owned()]),
            participant_volumes: BTreeMap::from([(
                "@bob:example.org".to_owned(),
                PersistedParticipantVolume {
                    voice_gain: 1.5,
                    voice_muted: false,
                    screenshare_gain: 0.75,
                    screenshare_muted: true,
                },
            )]),
            room_drafts: BTreeMap::from([(
                "!general:example.org".to_owned(),
                RoomDraft {
                    body: "draft message".to_owned(),
                    reply_to_event_id: Some("$ev1".to_owned()),
                },
            )]),
            auto_check_updates: false,
            last_seen_whats_new_version: Some("0.4.15".to_owned()),
            minimize_to_tray_on_close: false,
            minimize_to_tray_default_on_migrated: true,
            noise_suppression_enabled: false,
            noise_suppression_default_on_migrated: true,
            mic_input_gain: 1.5,
            auto_watch_screenshares: false,
            screenshare_audio_filter: ScreenshareAudioFilter::include(["firefox"]),
            cue_sounds_volume: 0.45,
            cue_join_leave_enabled: false,
            cue_mute_deafen_enabled: false,
            cue_ringtone_enabled: false,
            last_user_status: SelectableUserStatus::DoNotDisturb,
            keybindings: KeybindingsConfig::default(),
            quick_share: QuickShareDefaults::default(),
        };

        save_rtc_prefs(dir.path(), &saved).expect("save prefs");
        let loaded = load_rtc_prefs(dir.path());
        assert_eq!(loaded, saved);

        // Corrupt JSON degrades safely to default.
        fs::write(rtc_prefs_path(dir.path()), b"{not valid json").expect("write corrupt");
        assert_eq!(load_rtc_prefs(dir.path()), PersistedRtcPrefs::default());
    }

    #[test]
    fn minimize_to_tray_default_and_one_time_upgrade_migration() {
        // 1. Fresh default prefs has minimize-to-tray enabled and migration marked complete.
        let fresh = PersistedRtcPrefs::default();
        assert!(fresh.minimize_to_tray_on_close);
        assert!(fresh.minimize_to_tray_default_on_migrated);

        // 2. Legacy prefs with minimize_to_tray_on_close=false (and no migration marker)
        //    overrides to true, marks migration done, and persists cleanly.
        let legacy_dir = TempDir::new().expect("tempdir");
        let legacy_json = r#"{
            "gpu_prompt_completed": true,
            "minimize_to_tray_on_close": false
        }"#;
        fs::write(rtc_prefs_path(legacy_dir.path()), legacy_json).expect("write legacy");
        let migrated = load_rtc_prefs(legacy_dir.path());
        assert!(migrated.gpu_prompt_completed);
        assert!(migrated.minimize_to_tray_on_close);
        assert!(migrated.minimize_to_tray_default_on_migrated);

        let disk_after_migration: serde_json::Value =
            serde_json::from_slice(&fs::read(rtc_prefs_path(legacy_dir.path())).expect("read"))
                .expect("parse json");
        assert_eq!(disk_after_migration["minimize_to_tray_on_close"], true);
        assert_eq!(
            disk_after_migration["minimize_to_tray_default_on_migrated"],
            true
        );

        // 3. Already-migrated prefs with minimize_to_tray_on_close=false preserves user choice.
        let opt_out_dir = TempDir::new().expect("tempdir");
        let opt_out_json = r#"{
            "minimize_to_tray_on_close": false,
            "minimize_to_tray_default_on_migrated": true
        }"#;
        fs::write(rtc_prefs_path(opt_out_dir.path()), opt_out_json).expect("write opt-out");
        let opt_out = load_rtc_prefs(opt_out_dir.path());
        assert!(!opt_out.minimize_to_tray_on_close);
        assert!(opt_out.minimize_to_tray_default_on_migrated);
    }

    #[test]
    fn linux_sysfs_drm_validation_accepts_live_gpu_and_skips_stale_gpu() {
        let drm = TempDir::new().expect("tempdir");
        fs::create_dir_all(drm.path().join("card0/device")).unwrap();
        fs::create_dir_all(drm.path().join("card1/device")).unwrap();
        fs::create_dir_all(drm.path().join("card0-DP-1/device")).unwrap();

        fs::write(drm.path().join("card0/device/device"), "0x9a49\n").unwrap();
        fs::write(drm.path().join("card1/device/device"), "0x2484\n").unwrap();
        // Connector entries with '-' must be ignored even if nested
        fs::write(drm.path().join("card0-DP-1/device/device"), "0xdead\n").unwrap();

        let live_ids = read_drm_pci_device_ids_in(drm.path());
        assert_eq!(live_ids, vec![0x2484, 0x9a49]);

        let valid_prefs = PersistedRtcPrefs {
            selected_ui_gpu_device_id: Some(0x9a49),
            ..Default::default()
        };
        assert_eq!(
            resolve_linux_startup_device_id(&valid_prefs, &live_ids),
            Some(0x9a49)
        );
        assert_eq!(format_gpui_device_id(0x9a49), Some("0x9a49".to_owned()));
        assert_eq!(format_gpui_device_id(0x0042), Some("0x0042".to_owned()));
        assert_eq!(format_gpui_device_id(0), None);

        // Unplugged / stale GPU falls back safely to None.
        let stale_prefs = PersistedRtcPrefs {
            selected_ui_gpu_device_id: Some(0xbeef),
            ..Default::default()
        };
        assert_eq!(
            resolve_linux_startup_device_id(&stale_prefs, &live_ids),
            None
        );
    }

    #[test]
    fn windows_preference_values_and_startup_id_resolution() {
        assert_eq!(
            windows_gpu_preference_value(Some(GpuClass::Integrated)),
            "GpuPreference=1;"
        );
        assert_eq!(
            windows_gpu_preference_value(Some(GpuClass::Discrete)),
            "GpuPreference=2;"
        );
        assert_eq!(windows_gpu_preference_value(None), "GpuPreference=0;");

        let caps = HardwareCapabilities {
            gpus: vec![GpuInfo {
                id: "vk-0-8086:9a49".to_owned(),
                name: "Intel Iris Xe".to_owned(),
                vendor: GpuVendor::Intel,
                vendor_id: 0x8086,
                device_id: 0x9a49,
                class: GpuClass::Integrated,
                dedicated_vram_mb: None,
                driver_name: Some("i915".to_owned()),
                render_node: None,
            }],
            encoders: vec![],
            ..Default::default()
        };

        let prefs = PersistedRtcPrefs {
            selected_ui_gpu_id: Some("vk-0-8086:9a49".to_owned()),
            selected_ui_gpu_device_id: Some(0x9a49),
            ..Default::default()
        };
        assert_eq!(
            resolve_active_startup_gpu_id(&prefs, &caps, Some(0x9a49)),
            Some("vk-0-8086:9a49".to_owned())
        );

        let stale = PersistedRtcPrefs {
            selected_ui_gpu_id: Some("missing-gpu".to_owned()),
            selected_ui_gpu_device_id: Some(0xbeef),
            ..Default::default()
        };
        assert_eq!(resolve_active_startup_gpu_id(&stale, &caps, None), None);
    }

    #[test]
    fn coerces_persisted_unsupported_av1_and_stale_backend_for_gtx_1650_super() {
        use ratrix_media::{software_fallback_encoder, EncoderCapability};

        let caps = HardwareCapabilities {
            gpus: vec![GpuInfo {
                id: "dgpu".to_owned(),
                name: "NVIDIA GeForce GTX 1650 SUPER".to_owned(),
                vendor: GpuVendor::Nvidia,
                vendor_id: 0x10de,
                device_id: 0x2187,
                class: GpuClass::Discrete,
                dedicated_vram_mb: Some(4096),
                driver_name: Some("nvidia".to_owned()),
                render_node: None,
            }],
            encoders: vec![
                EncoderCapability {
                    backend: EncoderBackend::Nvenc,
                    display_name: "NVIDIA NVENC".to_owned(),
                    gpu_id: Some("dgpu".to_owned()),
                    gpu_class: Some(GpuClass::Discrete),
                    supported_codecs: vec![VideoCodec::H264],
                    vram_fps_tradeoff: "NVENC".to_owned(),
                    is_hardware: true,
                    available: false,
                },
                software_fallback_encoder(),
            ],
            ..Default::default()
        };

        let mut prefs = PersistedRtcPrefs {
            default_screenshare_codec: Some(VideoCodec::Av1),
            default_encoder_backend: Some(EncoderBackend::Nvenc),
            ..Default::default()
        };
        assert!(coerce_persisted_prefs_for_hardware(&mut prefs, &caps));
        assert_eq!(prefs.default_screenshare_codec, Some(VideoCodec::H264));
        assert_eq!(prefs.default_encoder_backend, None);

        // Re-running is idempotent.
        assert!(!coerce_persisted_prefs_for_hardware(&mut prefs, &caps));
    }

    #[test]
    fn participant_volumes_backwards_compatible_load_clamp_prune_and_cap() {
        let dir = TempDir::new().expect("tempdir");

        // Legacy JSON without `participant_volumes` loads cleanly.
        let legacy_json = r#"{
            "gpu_prompt_completed": true,
            "soundboard_master_volume": 0.8
        }"#;
        fs::write(rtc_prefs_path(dir.path()), legacy_json).expect("write legacy");
        let legacy = load_rtc_prefs(dir.path());
        assert!(legacy.gpu_prompt_completed);
        assert!(legacy.participant_volumes.is_empty());

        // Corrupted / manually edited out-of-range values clamp on load, and defaults prune.
        let dirty_json = r#"{
            "participant_volumes": {
                "@bob:example.org:BDEV": {
                    "voice_gain": 4.2,
                    "voice_muted": false,
                    "screenshare_gain": -0.7,
                    "screenshare_muted": true
                },
                "@alice:example.org": {
                    "voice_gain": 1.00001,
                    "voice_muted": false,
                    "screenshare_gain": 1.0,
                    "screenshare_muted": false
                },
                "@nan:example.org": {
                    "voice_gain": 1e40,
                    "voice_muted": false,
                    "screenshare_gain": 1.0,
                    "screenshare_muted": false
                }
            }
        }"#;
        fs::write(rtc_prefs_path(dir.path()), dirty_json).expect("write dirty");
        let mut loaded = load_rtc_prefs(dir.path());
        assert_eq!(loaded.participant_volumes.len(), 1);
        assert_eq!(
            loaded.participant_volumes.get("@bob:example.org"),
            Some(&PersistedParticipantVolume {
                voice_gain: 2.0,
                voice_muted: false,
                screenshare_gain: 0.0,
                screenshare_muted: true,
            })
        );

        // Returning Bob to defaults prunes the entry out completely.
        assert!(loaded.update_participant_stream_volume(
            "@bob:example.org:OTHERDEV",
            AudioTrackRole::Voice,
            1.0,
        ));
        assert!(loaded.update_participant_stream_volume(
            "@bob:example.org",
            AudioTrackRole::ScreenShareAudio,
            1.0,
        ));
        assert!(loaded.update_participant_stream_muted(
            "@bob:example.org",
            AudioTrackRole::ScreenShareAudio,
            false,
        ));
        assert!(loaded.participant_volumes.is_empty());

        // Cap enforcement at MAX_PERSISTED_PARTICIPANT_VOLUMES (512).
        for idx in 0..(MAX_PERSISTED_PARTICIPANT_VOLUMES + 25) {
            loaded.update_participant_stream_volume(
                &format!("@user{idx:04}:example.org"),
                AudioTrackRole::Voice,
                1.25,
            );
        }
        assert_eq!(
            loaded.participant_volumes.len(),
            MAX_PERSISTED_PARTICIPANT_VOLUMES
        );
    }

    #[test]
    fn room_drafts_backwards_compatible_load_prune_truncate_and_cap() {
        use ratrix_core::{MAX_ROOM_DRAFTS, MAX_ROOM_DRAFT_BODY_BYTES};

        let dir = TempDir::new().expect("tempdir");

        // Legacy JSON without `room_drafts` loads cleanly.
        let legacy_json = r#"{ "gpu_prompt_completed": true }"#;
        fs::write(rtc_prefs_path(dir.path()), legacy_json).expect("write legacy");
        let legacy = load_rtc_prefs(dir.path());
        assert!(legacy.room_drafts.is_empty());

        // Dirty JSON with whitespace-only drafts, oversized body, and valid reply-only draft.
        let huge_body = "é".repeat(10_000);
        let dirty_json = serde_json::json!({
            "room_drafts": {
                " !r1:example.org ": { "body": "hello", "reply_to_event_id": " $ev1 " },
                "!empty:example.org": { "body": "   \n ", "reply_to_event_id": null },
                "!reply_only:example.org": { "body": "  ", "reply_to_event_id": "$ev2" },
                "!huge:example.org": { "body": huge_body, "reply_to_event_id": null }
            }
        });
        fs::write(
            rtc_prefs_path(dir.path()),
            serde_json::to_vec(&dirty_json).unwrap(),
        )
        .expect("write dirty");

        let mut loaded = load_rtc_prefs(dir.path());
        assert_eq!(loaded.room_drafts.len(), 3);
        assert_eq!(
            loaded.room_drafts.get("!r1:example.org"),
            Some(&RoomDraft {
                body: "hello".to_owned(),
                reply_to_event_id: Some("$ev1".to_owned()),
            })
        );
        assert_eq!(
            loaded.room_drafts.get("!reply_only:example.org"),
            Some(&RoomDraft {
                body: String::new(),
                reply_to_event_id: Some("$ev2".to_owned()),
            })
        );
        let huge_loaded = loaded.room_drafts.get("!huge:example.org").unwrap();
        assert!(huge_loaded.body.len() <= MAX_ROOM_DRAFT_BODY_BYTES);
        assert!(huge_loaded.body.is_char_boundary(huge_loaded.body.len()));

        // Cap enforcement at MAX_ROOM_DRAFTS (256).
        let mut many = BTreeMap::new();
        for idx in 0..(MAX_ROOM_DRAFTS + 20) {
            many.insert(
                format!("!r{idx:04}:example.org"),
                RoomDraft {
                    body: "x".to_owned(),
                    reply_to_event_id: None,
                },
            );
        }
        assert!(loaded.replace_room_drafts(many));
        assert_eq!(loaded.room_drafts.len(), MAX_ROOM_DRAFTS);
        assert!(!loaded.replace_room_drafts(loaded.room_drafts.clone()));
    }

    #[test]
    fn reset_audio_defaults_resets_audio_and_preserves_gpu_drafts_and_mixer() {
        let mut prefs = PersistedRtcPrefs {
            selected_ui_gpu_id: Some("vk-0-8086:9a49".to_owned()),
            selected_ui_gpu_device_id: Some(0x9a49),
            selected_ui_gpu_class: Some(GpuClass::Integrated),
            gpu_prompt_completed: true,
            default_encoder_backend: Some(EncoderBackend::Vaapi),
            default_screenshare_codec: Some(VideoCodec::Vp9),
            voice_profile: VoiceProfile::Balanced,
            voice_profile_balanced_default_migrated: true,
            voice_input_mode: VoiceInputMode::PushToTalk {
                release_delay_ms: 400,
            },
            voice_auto_sensitivity: false,
            ptt_preferred_trigger: Some("F13".to_owned()),
            selected_audio_input: Some("USB Studio Mic".to_owned()),
            selected_audio_output: Some("Reference Headphones".to_owned()),
            soundboard_master_volume: 0.35,
            soundboard_muted_users: BTreeSet::from(["@spam:example.org".to_owned()]),
            participant_volumes: BTreeMap::from([(
                "@bob:example.org".to_owned(),
                PersistedParticipantVolume {
                    voice_gain: 1.6,
                    voice_muted: false,
                    screenshare_gain: 0.4,
                    screenshare_muted: true,
                },
            )]),
            room_drafts: BTreeMap::from([(
                "!general:example.org".to_owned(),
                RoomDraft {
                    body: "unsent draft".to_owned(),
                    reply_to_event_id: Some("$ev9".to_owned()),
                },
            )]),
            auto_check_updates: true,
            last_seen_whats_new_version: None,
            minimize_to_tray_on_close: true,
            minimize_to_tray_default_on_migrated: true,
            noise_suppression_enabled: true,
            noise_suppression_default_on_migrated: true,
            mic_input_gain: ratrix_rtc::DEFAULT_MIC_INPUT_GAIN,
            auto_watch_screenshares: true,
            screenshare_audio_filter: ScreenshareAudioFilter::default(),
            cue_sounds_volume: 0.25,
            cue_join_leave_enabled: false,
            cue_mute_deafen_enabled: false,
            cue_ringtone_enabled: false,
            last_user_status: SelectableUserStatus::Invisible,
            keybindings: KeybindingsConfig::default(),
            quick_share: QuickShareDefaults::default(),
        };

        prefs.reset_audio_defaults();

        assert_eq!(prefs.voice_profile, VoiceProfile::default());
        assert_eq!(prefs.voice_input_mode, VoiceInputMode::default());
        assert_eq!(prefs.ptt_preferred_trigger, None);
        assert_eq!(prefs.selected_audio_input, None);
        assert_eq!(prefs.selected_audio_output, None);
        assert!((prefs.soundboard_master_volume - DEFAULT_SOUNDBOARD_MASTER_VOLUME).abs() < 1e-6);
        assert!((prefs.cue_sounds_volume - DEFAULT_CUE_SOUNDS_VOLUME).abs() < 1e-6);
        assert!(prefs.cue_join_leave_enabled);
        assert!(prefs.cue_mute_deafen_enabled);
        assert!(prefs.cue_ringtone_enabled);

        // Non-audio & per-user mixer state preserved.
        assert_eq!(prefs.selected_ui_gpu_id.as_deref(), Some("vk-0-8086:9a49"));
        assert_eq!(prefs.selected_ui_gpu_device_id, Some(0x9a49));
        assert_eq!(prefs.selected_ui_gpu_class, Some(GpuClass::Integrated));
        assert!(prefs.gpu_prompt_completed);
        assert_eq!(prefs.default_encoder_backend, Some(EncoderBackend::Vaapi));
        assert_eq!(prefs.default_screenshare_codec, Some(VideoCodec::Vp9));
        assert_eq!(
            prefs.soundboard_muted_users,
            BTreeSet::from(["@spam:example.org".to_owned()])
        );
        assert_eq!(prefs.participant_volumes.len(), 1);
        assert_eq!(prefs.room_drafts.len(), 1);
    }

    #[test]
    fn cue_prefs_serde_defaults_and_clamping() {
        // Legacy JSON without cue_* fields deserializes with defaults.
        let legacy: PersistedRtcPrefs =
            serde_json::from_str("{}").expect("deserialize empty legacy prefs");
        assert!((legacy.cue_sounds_volume - DEFAULT_CUE_SOUNDS_VOLUME).abs() < 1e-6);
        assert!(legacy.cue_join_leave_enabled);
        assert!(legacy.cue_mute_deafen_enabled);
        assert!(legacy.cue_ringtone_enabled);

        // Out-of-range cue_sounds_volume is clamped on load.
        let dir = tempfile::tempdir().unwrap();
        let raw_high = serde_json::json!({
            "cue_sounds_volume": 2.5,
            "cue_join_leave_enabled": false,
            "cue_mute_deafen_enabled": true,
            "cue_ringtone_enabled": false
        });
        fs::write(
            rtc_prefs_path(dir.path()),
            serde_json::to_vec(&raw_high).unwrap(),
        )
        .unwrap();
        let loaded = load_rtc_prefs(dir.path());
        assert!((loaded.cue_sounds_volume - 1.0).abs() < 1e-6);
        assert!(!loaded.cue_join_leave_enabled);
        assert!(loaded.cue_mute_deafen_enabled);
        assert!(!loaded.cue_ringtone_enabled);

        let raw_low = serde_json::json!({ "cue_sounds_volume": -0.5 });
        fs::write(
            rtc_prefs_path(dir.path()),
            serde_json::to_vec(&raw_low).unwrap(),
        )
        .unwrap();
        let loaded_low = load_rtc_prefs(dir.path());
        assert!((loaded_low.cue_sounds_volume - 0.0).abs() < 1e-6);
    }

    #[test]
    fn noise_suppression_default_on_migration_and_mic_input_gain_clamping() {
        let dir = tempfile::tempdir().unwrap();

        // 1. Fresh default enables RNNoise and sets unity mic gain.
        let fresh = PersistedRtcPrefs::default();
        assert!(fresh.noise_suppression_enabled);
        assert!(fresh.noise_suppression_default_on_migrated);
        assert_eq!(fresh.mic_input_gain, ratrix_rtc::DEFAULT_MIC_INPUT_GAIN);

        // 2. Legacy prefs lacking migration flag migrate once to true and clamp mic_input_gain.
        let legacy_json = serde_json::json!({
            "noise_suppression_enabled": false,
            "mic_input_gain": 99.0
        });
        fs::write(
            rtc_prefs_path(dir.path()),
            serde_json::to_vec(&legacy_json).unwrap(),
        )
        .unwrap();
        let migrated = load_rtc_prefs(dir.path());
        assert!(migrated.noise_suppression_enabled);
        assert!(migrated.noise_suppression_default_on_migrated);
        assert_eq!(migrated.mic_input_gain, ratrix_rtc::MIC_INPUT_GAIN_MAX);

        // 3. Explicit opt-out after migration is preserved across reloads.
        let opt_out_json = serde_json::json!({
            "noise_suppression_enabled": false,
            "noise_suppression_default_on_migrated": true,
            "mic_input_gain": 0.1
        });
        fs::write(
            rtc_prefs_path(dir.path()),
            serde_json::to_vec(&opt_out_json).unwrap(),
        )
        .unwrap();
        let opt_out = load_rtc_prefs(dir.path());
        assert!(!opt_out.noise_suppression_enabled);
        assert!(opt_out.noise_suppression_default_on_migrated);
        assert_eq!(opt_out.mic_input_gain, ratrix_rtc::MIC_INPUT_GAIN_MIN);
    }

    #[test]
    fn auto_watch_screenshares_defaults_true_and_persists_false() {
        let dir = tempfile::tempdir().unwrap();

        assert!(PersistedRtcPrefs::default().auto_watch_screenshares);

        // Legacy config missing `auto_watch_screenshares` defaults to `true`.
        let legacy_json = serde_json::json!({
            "noise_suppression_enabled": true
        });
        fs::write(
            rtc_prefs_path(dir.path()),
            serde_json::to_vec(&legacy_json).unwrap(),
        )
        .unwrap();
        assert!(load_rtc_prefs(dir.path()).auto_watch_screenshares);

        // Explicit `false` persists cleanly across save/load round-trips.
        let prefs = PersistedRtcPrefs {
            auto_watch_screenshares: false,
            ..Default::default()
        };
        save_rtc_prefs(dir.path(), &prefs).unwrap();
        assert!(!load_rtc_prefs(dir.path()).auto_watch_screenshares);
    }

    #[test]
    fn voice_profile_balanced_default_and_one_time_migration() {
        // 1. Fresh default prefs uses Balanced (AEC3 ON) with migration marked complete.
        let fresh = PersistedRtcPrefs::default();
        assert_eq!(fresh.voice_profile, VoiceProfile::Balanced);
        assert!(fresh.voice_profile_balanced_default_migrated);

        // 2. Legacy JSON omitting `voice_profile` defaults and migrates to Balanced.
        let omitted_dir = TempDir::new().expect("tempdir");
        fs::write(
            rtc_prefs_path(omitted_dir.path()),
            r#"{"gpu_prompt_completed": true}"#,
        )
        .unwrap();
        let omitted = load_rtc_prefs(omitted_dir.path());
        assert_eq!(omitted.voice_profile, VoiceProfile::Balanced);
        assert!(omitted.voice_profile_balanced_default_migrated);

        // 3. Pre-v0.4.6 JSON with StudioPure and missing migration flag flips once to Balanced.
        let legacy_dir = TempDir::new().expect("tempdir");
        fs::write(
            rtc_prefs_path(legacy_dir.path()),
            r#"{"voice_profile": "StudioPure"}"#,
        )
        .unwrap();
        let migrated = load_rtc_prefs(legacy_dir.path());
        assert_eq!(migrated.voice_profile, VoiceProfile::Balanced);
        assert!(migrated.voice_profile_balanced_default_migrated);
        let disk_after: serde_json::Value =
            serde_json::from_slice(&fs::read(rtc_prefs_path(legacy_dir.path())).unwrap()).unwrap();
        assert_eq!(disk_after["voice_profile"], "Balanced");
        assert_eq!(disk_after["voice_profile_balanced_default_migrated"], true);

        // 4. v0.4.6+ JSON with StudioPure and migration flag true preserves explicit opt-out.
        let opt_out_dir = TempDir::new().expect("tempdir");
        fs::write(
            rtc_prefs_path(opt_out_dir.path()),
            r#"{"voice_profile": "StudioPure", "voice_profile_balanced_default_migrated": true}"#,
        )
        .unwrap();
        let opt_out = load_rtc_prefs(opt_out_dir.path());
        assert_eq!(opt_out.voice_profile, VoiceProfile::StudioPure);
        assert!(opt_out.voice_profile_balanced_default_migrated);

        // 5. reset_audio_defaults() restores Balanced and keeps migration marked complete.
        let mut reset_target = opt_out;
        reset_target.reset_audio_defaults();
        assert_eq!(reset_target.voice_profile, VoiceProfile::Balanced);
        assert!(reset_target.voice_profile_balanced_default_migrated);
    }

    #[test]
    fn voice_auto_sensitivity_legacy_json_defaults_true_and_persists_false() {
        let dir = TempDir::new().expect("tempdir");

        // 1. Fresh default enables auto_sensitivity.
        let fresh = PersistedRtcPrefs::default();
        assert!(fresh.voice_auto_sensitivity);
        assert_eq!(
            fresh.voice_input_mode,
            VoiceInputMode::VoiceActivity {
                threshold_dbfs: ratrix_rtc::DEFAULT_VAD_THRESHOLD_DBFS,
                holdover_ms: ratrix_rtc::DEFAULT_VAD_HOLDOVER_MS,
                auto_sensitivity: true,
            }
        );

        // 2. Legacy JSON without `voice_auto_sensitivity` and with legacy `VoiceActivity`
        //    (missing `auto_sensitivity`) deserializes with `auto_sensitivity = true`.
        let legacy_json = r#"{
            "voice_input_mode": {
                "VoiceActivity": {
                    "threshold_dbfs": -38.0,
                    "holdover_ms": 400
                }
            }
        }"#;
        fs::write(rtc_prefs_path(dir.path()), legacy_json).expect("write legacy");
        let loaded = load_rtc_prefs(dir.path());
        assert!(loaded.voice_auto_sensitivity);
        assert_eq!(
            loaded.voice_input_mode,
            VoiceInputMode::VoiceActivity {
                threshold_dbfs: -38.0,
                holdover_ms: 400,
                auto_sensitivity: true,
            }
        );

        // 3. Explicit `auto_sensitivity: false` round-trips cleanly.
        let mut manual = loaded;
        manual.voice_auto_sensitivity = false;
        manual.voice_input_mode = VoiceInputMode::VoiceActivity {
            threshold_dbfs: -36.0,
            holdover_ms: 250,
            auto_sensitivity: false,
        };
        save_rtc_prefs(dir.path(), &manual).expect("save manual");
        let reloaded = load_rtc_prefs(dir.path());
        assert!(!reloaded.voice_auto_sensitivity);
        assert_eq!(
            reloaded.voice_input_mode,
            VoiceInputMode::VoiceActivity {
                threshold_dbfs: -36.0,
                holdover_ms: 250,
                auto_sensitivity: false,
            }
        );

        // 4. reset_audio_defaults() restores auto_sensitivity = true.
        let mut reset_target = reloaded;
        reset_target.reset_audio_defaults();
        assert!(reset_target.voice_auto_sensitivity);
        assert_eq!(reset_target.voice_input_mode, VoiceInputMode::default());
    }

    #[test]
    fn last_user_status_fallback_defaults_to_online_and_round_trips() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Missing field in legacy prefs defaults cleanly to Online.
        fs::write(rtc_prefs_path(dir.path()), "{}").expect("write legacy");
        let loaded = load_rtc_prefs(dir.path());
        assert_eq!(loaded.last_user_status, SelectableUserStatus::Online);

        for status in SelectableUserStatus::ALL {
            let mut prefs = loaded.clone();
            prefs.last_user_status = status;
            save_rtc_prefs(dir.path(), &prefs).expect("save status");
            let reloaded = load_rtc_prefs(dir.path());
            assert_eq!(reloaded.last_user_status, status);
        }
    }

    #[test]
    fn screenshare_audio_filter_prefs_default_sanitize_and_round_trip() {
        let dir = tempfile::tempdir().expect("tempdir");
        // Missing field in legacy prefs defaults to ExcludeApps with empty exclusion list.
        fs::write(rtc_prefs_path(dir.path()), "{}").expect("write legacy");
        let loaded = load_rtc_prefs(dir.path());
        assert_eq!(
            loaded.screenshare_audio_filter,
            ScreenshareAudioFilter::default()
        );

        let mut prefs = loaded;
        prefs.screenshare_audio_filter = ScreenshareAudioFilter {
            mode: ratrix_media::ScreenshareAudioFilterMode::IncludeApps,
            app_ids: vec![
                "Firefox".to_owned(),
                "ratrix".to_owned(),
                "easyeffects".to_owned(),
                "Spotify.exe".to_owned(),
            ],
        };
        save_rtc_prefs(dir.path(), &prefs).expect("save filter");
        let reloaded = load_rtc_prefs(dir.path());
        assert_eq!(
            reloaded.screenshare_audio_filter,
            ScreenshareAudioFilter::include(["firefox", "spotify"])
        );
    }

    #[test]
    fn keybindings_backward_compatible_upgrade_merge_and_roundtrip() {
        use ratrix_ui::{KeyChord, KeyModifiers};

        let dir = TempDir::new().expect("tempdir");

        // 1. Legacy rtc_prefs.json without `keybindings` loads all defaults and syncs existing PTT trigger.
        fs::write(
            rtc_prefs_path(dir.path()),
            r#"{"ptt_preferred_trigger": "Control+Alt+v"}"#,
        )
        .expect("write legacy prefs");
        let upgraded = load_rtc_prefs(dir.path());
        assert_eq!(
            upgraded.keybindings.get(KeybindAction::QuickSwitcher),
            KeyChord::new(KeyModifiers::CTRL, "k").as_ref()
        );
        assert_eq!(
            upgraded.keybindings.get(KeybindAction::PushToTalk),
            KeyChord::parse_trigger_string("Control+Alt+v").as_ref()
        );

        // 2. Partial `keybindings` map (simulating newly added actions) preserves explicit `null`
        //    and custom bindings while merging defaults for omitted actions.
        fs::write(
            rtc_prefs_path(dir.path()),
            r#"{
                "keybindings": {
                    "bindings": {
                        "quick_switcher": null,
                        "disconnect_call": {
                            "modifiers": { "control": true, "alt": false, "shift": true, "platform": false },
                            "key": "Q"
                        }
                    }
                }
            }"#,
        )
        .expect("write partial keybindings");
        let merged = load_rtc_prefs(dir.path());
        assert_eq!(merged.keybindings.get(KeybindAction::QuickSwitcher), None);
        assert_eq!(
            merged.keybindings.get(KeybindAction::DisconnectCall),
            KeyChord::new(KeyModifiers::CTRL_SHIFT, "q").as_ref()
        );
        // Omitted action receives its default.
        assert_eq!(
            merged.keybindings.get(KeybindAction::ToggleMute),
            KeyChord::new(KeyModifiers::CTRL_SHIFT, "m").as_ref()
        );

        // 3. Round-trip persistence preserves custom chords and explicit unbinds.
        save_rtc_prefs(dir.path(), &merged).expect("save merged");
        let reloaded = load_rtc_prefs(dir.path());
        assert_eq!(reloaded.keybindings, merged.keybindings);
    }

    #[test]
    fn global_hotkey_flags_backward_compatible_upgrade_sanitization_and_roundtrip() {
        let dir = TempDir::new().expect("tempdir");

        // 1. Legacy M3A `rtc_prefs.json` with `keybindings.bindings` but no `global_enabled`
        //    upgrades cleanly with ALL newly added global actions defaulting to OFF.
        fs::write(
            rtc_prefs_path(dir.path()),
            r#"{
                "keybindings": {
                    "bindings": {
                        "toggle_mute": {
                            "modifiers": { "control": true, "alt": false, "shift": true, "platform": false },
                            "key": "m"
                        }
                    }
                }
            }"#,
        )
        .expect("write m3a prefs");
        let upgraded = load_rtc_prefs(dir.path());
        assert!(!upgraded.keybindings.has_any_global_enabled());
        assert!(!upgraded
            .keybindings
            .is_global_enabled(KeybindAction::ToggleMute));
        assert!(!upgraded
            .keybindings
            .is_global_enabled(KeybindAction::ToggleDeafen));
        assert!(!upgraded
            .keybindings
            .is_global_enabled(KeybindAction::DisconnectCall));
        assert!(!upgraded
            .keybindings
            .is_global_enabled(KeybindAction::ToggleScreenshare));

        // 2. Sanitization drops non-global-eligible actions while preserving valid opt-ins.
        fs::write(
            rtc_prefs_path(dir.path()),
            r#"{
                "keybindings": {
                    "global_enabled": ["toggle_mute", "disconnect_call", "quick_switcher"]
                }
            }"#,
        )
        .expect("write global_enabled prefs");
        let loaded = load_rtc_prefs(dir.path());
        assert!(loaded
            .keybindings
            .is_global_enabled(KeybindAction::ToggleMute));
        assert!(loaded
            .keybindings
            .is_global_enabled(KeybindAction::DisconnectCall));
        assert!(!loaded
            .keybindings
            .global_enabled
            .contains(&KeybindAction::QuickSwitcher));

        // 3. Round-trip save/load preserves opt-in global flags.
        save_rtc_prefs(dir.path(), &loaded).expect("save global_enabled");
        let reloaded = load_rtc_prefs(dir.path());
        assert_eq!(
            reloaded.keybindings.global_enabled,
            loaded.keybindings.global_enabled
        );
    }

    #[test]
    fn quick_share_defaults_backward_compatible_serde_and_roundtrip_persistence() {
        let dir = TempDir::new().expect("tempdir");

        // 1. Legacy rtc_prefs.json without `quick_share` loads with full defaults.
        fs::write(
            rtc_prefs_path(dir.path()),
            r#"{ "auto_watch_screenshares": true }"#,
        )
        .expect("write legacy prefs");
        let upgraded = load_rtc_prefs(dir.path());
        assert_eq!(upgraded.quick_share, QuickShareDefaults::default());
        assert_eq!(
            upgraded.quick_share.resolution,
            ratrix_ui::UiResolutionPreset::Native
        );
        assert_eq!(
            upgraded.quick_share.fps,
            ratrix_ui::UiFrameRatePreset::Fps30
        );
        assert_eq!(upgraded.quick_share.bitrate_kbps, None);
        assert!(upgraded.quick_share.include_system_audio);

        // 2. Partial quick_share JSON with invalid window monitor_id sanitizes cleanly.
        fs::write(
            rtc_prefs_path(dir.path()),
            r#"{
                "quick_share": {
                    "resolution": "P1440",
                    "fps": "Fps60",
                    "default_monitor_id": "window:99:ForbiddenWindow",
                    "wayland_quick_share_restore_token": "  tok-wayland-mon-2  "
                }
            }"#,
        )
        .expect("write partial quick_share");
        let loaded = load_rtc_prefs(dir.path());
        assert_eq!(
            loaded.quick_share.resolution,
            ratrix_ui::UiResolutionPreset::P1440
        );
        assert_eq!(loaded.quick_share.fps, ratrix_ui::UiFrameRatePreset::Fps60);
        assert_eq!(loaded.quick_share.bitrate_kbps, None);
        assert_eq!(loaded.quick_share.effective_bitrate_kbps(), 9_500);
        assert_eq!(loaded.quick_share.default_monitor_id, None);
        assert_eq!(
            loaded
                .quick_share
                .wayland_quick_share_restore_token
                .as_deref(),
            Some("tok-wayland-mon-2")
        );

        // 3. Round-trip save/load preserves custom monitor ID, bitrate override, and Wayland token.
        let mut custom = loaded;
        custom.quick_share.default_monitor_id = Some("monitor:1:DP-2".to_owned());
        custom.quick_share.bitrate_kbps = Some(8_000);
        custom.quick_share.include_system_audio = false;
        save_rtc_prefs(dir.path(), &custom).expect("save custom quick_share");
        let reloaded = load_rtc_prefs(dir.path());
        assert_eq!(reloaded.quick_share, custom.quick_share);
    }
}
