//! Persisted RTC, Voice, and Graphics preferences (`<store_dir>/rtc_prefs.json`) plus
//! single-threaded startup UI GPU selection for Linux (Vulkan `GPUI_DEVICE_ID`) and
//! Windows (`HKCU\Software\Microsoft\DirectX\UserGpuPreferences`).

use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use ratrix_media::{
    EncoderBackend, GpuClass, HardwareCapabilities, VideoCodec, DEFAULT_SOUNDBOARD_MASTER_VOLUME,
};
use ratrix_rtc::{VoiceInputMode, VoiceProfile};
use serde::{Deserialize, Serialize};

const RTC_PREFS_FILENAME: &str = "rtc_prefs.json";
const RTC_PREFS_TMP_FILENAME: &str = "rtc_prefs.json.tmp";

#[cfg(target_os = "linux")]
const LINUX_DRM_CLASS_DIR: &str = "/sys/class/drm";

fn default_soundboard_master_volume() -> f32 {
    DEFAULT_SOUNDBOARD_MASTER_VOLUME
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
    #[serde(default)]
    pub voice_profile: VoiceProfile,
    #[serde(default)]
    pub voice_input_mode: VoiceInputMode,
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
            voice_input_mode: VoiceInputMode::default(),
            ptt_preferred_trigger: None,
            selected_audio_input: None,
            selected_audio_output: None,
            soundboard_master_volume: DEFAULT_SOUNDBOARD_MASTER_VOLUME,
            soundboard_muted_users: BTreeSet::new(),
        }
    }
}

/// Resolves the canonical preferences path inside `store_dir`.
#[inline]
pub fn rtc_prefs_path(store_dir: &Path) -> PathBuf {
    store_dir.join(RTC_PREFS_FILENAME)
}

/// Loads persisted preferences from `<store_dir>/rtc_prefs.json`, returning defaults if absent or invalid.
pub fn load_rtc_prefs(store_dir: &Path) -> PersistedRtcPrefs {
    let path = rtc_prefs_path(store_dir);
    let Ok(bytes) = fs::read(&path) else {
        return PersistedRtcPrefs::default();
    };
    match serde_json::from_slice::<PersistedRtcPrefs>(&bytes) {
        Ok(prefs) => prefs,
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

    changed
}

#[cfg(test)]
mod tests {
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
            voice_input_mode: VoiceInputMode::PushToTalk {
                release_delay_ms: 150,
            },
            ptt_preferred_trigger: Some("F13".to_owned()),
            selected_audio_input: Some("USB Studio Mic".to_owned()),
            selected_audio_output: Some("Studio Headphones".to_owned()),
            soundboard_master_volume: 0.65,
            soundboard_muted_users: BTreeSet::from(["@spam:example.org".to_owned()]),
        };

        save_rtc_prefs(dir.path(), &saved).expect("save prefs");
        let loaded = load_rtc_prefs(dir.path());
        assert_eq!(loaded, saved);

        // Corrupt JSON degrades safely to default.
        fs::write(rtc_prefs_path(dir.path()), b"{not valid json").expect("write corrupt");
        assert_eq!(load_rtc_prefs(dir.path()), PersistedRtcPrefs::default());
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
}
