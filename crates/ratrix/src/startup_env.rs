//! Linux NVIDIA-only startup environment guard (P01 `T1-2`, v0.5.0 M1).
//!
//! 1. **GLVND EGL pin:** GPUI's wgpu renderer can load EGL (`libEGL.so.1`), which loads *every*
//!    vendor listed under `glvnd/egl_vendor.d`, so on a proprietary-NVIDIA machine Mesa's
//!    `libEGL_mesa` → `libgallium` → `libLLVM` (~100 MiB RSS) is mapped although Mesa cannot drive
//!    any GPU there. libwebrtc's VA-API probe reaches the same glvnd path via `nvidia-vaapi-driver`.
//! 2. **Vulkan ICD pin (`VK_DRIVER_FILES`):** Linux distros commonly ship Mesa's `lvp_icd.json`
//!    (`libvulkan_lvp.so` / `lavapipe` → `libLLVM`) alongside `nvidia_icd.json` under
//!    `/usr/share/vulkan/icd.d`. Pinning `VK_DRIVER_FILES` on proprietary-NVIDIA-only hosts
//!    prevents the Vulkan loader from mapping `libvulkan_lvp.so` or exposing `lavapipe` ahead of
//!    the hardware GPU.
//!
//! Both pins apply **only** when every DRM GPU is NVIDIA (`0x10de`) bound to the proprietary
//! `nvidia` kernel driver. Nouveau (Mesa *is* its hardware driver), hybrid laptops (Intel/AMD +
//! NVIDIA), AMD/Intel-only systems, and explicit user environment overrides are always respected.
//!
//! Child processes Ratrix spawns itself (updater, `xdg-open`, terminals) get every injected
//! variable removed again via [`scrub_injected_env`], so they see the user's original environment.

use std::{
    ffi::OsStr,
    fs,
    path::{Path, PathBuf},
    process::Command,
    sync::OnceLock,
};

/// glvnd override: explicit list of EGL vendor JSON files.
pub const EGL_VENDOR_FILES_ENV: &str = "__EGL_VENDOR_LIBRARY_FILENAMES";
/// glvnd override: explicit list of EGL vendor JSON directories.
pub const EGL_VENDOR_DIRS_ENV: &str = "__EGL_VENDOR_LIBRARY_DIRS";

/// Vulkan loader override: explicit colon-separated list of Vulkan ICD JSON files.
pub const VK_DRIVER_FILES_ENV: &str = "VK_DRIVER_FILES";
/// Legacy Vulkan loader override respected as a user override.
pub const VK_ICD_FILENAMES_ENV: &str = "VK_ICD_FILENAMES";
/// Additive Vulkan loader override respected as a user override.
pub const VK_ADD_DRIVER_FILES_ENV: &str = "VK_ADD_DRIVER_FILES";

/// PCI vendor ID of NVIDIA.
pub const NVIDIA_PCI_VENDOR_ID: u32 = 0x10de;
/// Kernel driver name of the proprietary NVIDIA module.
pub const NVIDIA_PROPRIETARY_DRIVER: &str = "nvidia";

/// glvnd's default vendor-JSON search directories, in its lookup order.
pub const GLVND_EGL_VENDOR_DIRS: [&str; 2] =
    ["/etc/glvnd/egl_vendor.d", "/usr/share/glvnd/egl_vendor.d"];

/// Standard Khronos Vulkan loader ICD search directories, in lookup order.
pub const VULKAN_ICD_DIRS: [&str; 3] = [
    "/etc/vulkan/icd.d",
    "/usr/share/vulkan/icd.d",
    "/usr/local/share/vulkan/icd.d",
];

#[cfg(target_os = "linux")]
const LINUX_DRM_CLASS_DIR: &str = "/sys/class/drm";
const NVIDIA_EGL_LIBRARY_PREFIX: &str = "libEGL_nvidia";
const NVIDIA_VULKAN_LIBRARY_PREFIXES: [&str; 3] =
    ["libGLX_nvidia", "libvulkan_nvidia", "libnvidia-vulkan"];

/// One DRM GPU (`/sys/class/drm/cardN`) as seen at startup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DrmGpu {
    pub vendor_id: u32,
    pub driver: Option<String>,
}

/// Why the EGL vendor pin was not applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EglPinSkipReason {
    /// The user already set `__EGL_VENDOR_LIBRARY_FILENAMES` or `__EGL_VENDOR_LIBRARY_DIRS`.
    UserOverride,
    /// No DRM GPU with a PCI vendor was found.
    NoDrmGpus,
    /// At least one GPU is not NVIDIA on the proprietary driver (hybrid, AMD/Intel, nouveau).
    NotNvidiaProprietaryOnly,
    /// No glvnd vendor JSON pointing at `libEGL_nvidia` exists on disk.
    NvidiaVendorJsonMissing,
}

/// Outcome of [`decide_egl_vendor_pin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EglPinDecision {
    Apply(PathBuf),
    Skip(EglPinSkipReason),
}

/// Why the Vulkan ICD pin (`VK_DRIVER_FILES`) was not applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VulkanPinSkipReason {
    /// The user already set `VK_DRIVER_FILES`, `VK_ICD_FILENAMES`, or `VK_ADD_DRIVER_FILES`.
    UserOverride,
    /// No DRM GPU with a PCI vendor was found.
    NoDrmGpus,
    /// At least one GPU is not NVIDIA on the proprietary driver (hybrid, AMD/Intel, nouveau).
    NotNvidiaProprietaryOnly,
    /// No Vulkan ICD JSON pointing at NVIDIA's proprietary Vulkan driver exists on disk.
    NvidiaIcdJsonMissing,
}

/// Outcome of [`decide_vulkan_icd_pin`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VulkanPinDecision {
    /// Colon-separated value (or single path) to assign to `VK_DRIVER_FILES`.
    Apply(String),
    Skip(VulkanPinSkipReason),
}

/// Returns `true` when `gpus` is non-empty and every entry is NVIDIA on the proprietary driver.
pub fn is_nvidia_proprietary_only(gpus: &[DrmGpu]) -> bool {
    !gpus.is_empty()
        && gpus.iter().all(|gpu| {
            gpu.vendor_id == NVIDIA_PCI_VENDOR_ID
                && gpu.driver.as_deref() == Some(NVIDIA_PROPRIETARY_DRIVER)
        })
}

fn icd_library_path(json_text: &str) -> Option<String> {
    let value = serde_json::from_str::<serde_json::Value>(json_text).ok()?;
    value
        .get("ICD")
        .and_then(|icd| icd.get("library_path"))
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned)
}

/// Returns `true` when a glvnd vendor JSON's `library_path` names the NVIDIA EGL library.
pub fn vendor_json_targets_nvidia(json_text: &str) -> bool {
    icd_library_path(json_text)
        .as_deref()
        .and_then(|lib| Path::new(lib).file_name())
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with(NVIDIA_EGL_LIBRARY_PREFIX))
}

/// Returns `true` when a Vulkan ICD JSON's `library_path` names NVIDIA's proprietary Vulkan ICD.
pub fn vulkan_icd_targets_nvidia(json_text: &str) -> bool {
    icd_library_path(json_text)
        .as_deref()
        .and_then(|lib| Path::new(lib).file_name())
        .and_then(OsStr::to_str)
        .is_some_and(|name| {
            NVIDIA_VULKAN_LIBRARY_PREFIXES
                .iter()
                .any(|prefix| name.starts_with(prefix))
        })
}

fn looks_like_32bit_icd(path: &Path, json_text: &str) -> bool {
    let path_lower = path.to_string_lossy().to_ascii_lowercase();
    if path_lower.contains("i686") || path_lower.contains("i386") || path_lower.contains("lib32") {
        return true;
    }
    icd_library_path(json_text).is_some_and(|lib| {
        let lib_lower = lib.to_ascii_lowercase();
        lib_lower.contains("lib32") || lib_lower.contains("i386") || lib_lower.contains("i686")
    })
}

/// Pure decision: pin glvnd to the NVIDIA EGL vendor JSON or skip, and why.
///
/// `vendor_jsons` lists `(path, contents)` of the candidate vendor files in glvnd search order;
/// the first one targeting `libEGL_nvidia` wins.
pub fn decide_egl_vendor_pin(
    gpus: &[DrmGpu],
    user_vendor_files: Option<&OsStr>,
    user_vendor_dirs: Option<&OsStr>,
    vendor_jsons: &[(PathBuf, String)],
) -> EglPinDecision {
    if user_vendor_files.is_some() || user_vendor_dirs.is_some() {
        return EglPinDecision::Skip(EglPinSkipReason::UserOverride);
    }
    if gpus.is_empty() {
        return EglPinDecision::Skip(EglPinSkipReason::NoDrmGpus);
    }
    if !is_nvidia_proprietary_only(gpus) {
        return EglPinDecision::Skip(EglPinSkipReason::NotNvidiaProprietaryOnly);
    }
    vendor_jsons
        .iter()
        .find(|(_, text)| vendor_json_targets_nvidia(text))
        .map_or(
            EglPinDecision::Skip(EglPinSkipReason::NvidiaVendorJsonMissing),
            |(path, _)| EglPinDecision::Apply(path.clone()),
        )
}

/// Pure decision: pin `VK_DRIVER_FILES` to NVIDIA's proprietary Vulkan ICD JSON(s) on
/// proprietary-NVIDIA-only Linux hosts, preventing Mesa's `lvp_icd.json` (`lavapipe` / `libLLVM`)
/// from loading or racing adapter enumeration.
///
/// On 64-bit hosts (`is_64bit == true`), obvious 32-bit multilib ICD manifests (`i686`/`i386`/
/// `lib32`) are filtered out whenever at least one native 64-bit NVIDIA ICD manifest exists.
pub fn decide_vulkan_icd_pin(
    gpus: &[DrmGpu],
    user_vk_driver_files: Option<&OsStr>,
    user_vk_icd_filenames: Option<&OsStr>,
    user_vk_add_driver_files: Option<&OsStr>,
    icd_jsons: &[(PathBuf, String)],
    is_64bit: bool,
) -> VulkanPinDecision {
    if user_vk_driver_files.is_some()
        || user_vk_icd_filenames.is_some()
        || user_vk_add_driver_files.is_some()
    {
        return VulkanPinDecision::Skip(VulkanPinSkipReason::UserOverride);
    }
    if gpus.is_empty() {
        return VulkanPinDecision::Skip(VulkanPinSkipReason::NoDrmGpus);
    }
    if !is_nvidia_proprietary_only(gpus) {
        return VulkanPinDecision::Skip(VulkanPinSkipReason::NotNvidiaProprietaryOnly);
    }

    let matching: Vec<&(PathBuf, String)> = icd_jsons
        .iter()
        .filter(|(_, text)| vulkan_icd_targets_nvidia(text))
        .collect();
    if matching.is_empty() {
        return VulkanPinDecision::Skip(VulkanPinSkipReason::NvidiaIcdJsonMissing);
    }

    let preferred: Vec<&PathBuf> = if is_64bit {
        let non_32: Vec<&PathBuf> = matching
            .iter()
            .filter(|(path, text)| !looks_like_32bit_icd(path, text))
            .map(|(path, _)| path)
            .collect();
        if non_32.is_empty() {
            matching.iter().map(|(path, _)| path).collect()
        } else {
            non_32
        }
    } else {
        matching.iter().map(|(path, _)| path).collect()
    };

    let joined = preferred
        .into_iter()
        .map(|p| p.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(":");
    VulkanPinDecision::Apply(joined)
}

/// Reads `cardN/device/{vendor,uevent}` for every DRM card under `drm_root`
/// (connector entries such as `card0-DP-1` and vendor-less platform devices are skipped).
pub fn read_drm_gpus_in(drm_root: &Path) -> Vec<DrmGpu> {
    let Ok(entries) = fs::read_dir(drm_root) else {
        return Vec::new();
    };
    let mut cards: Vec<(String, DrmGpu)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let is_card = name
                .strip_prefix("card")
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
            if !is_card {
                return None;
            }
            let dev_dir = entry.path().join("device");
            let raw_vendor = fs::read_to_string(dev_dir.join("vendor")).ok()?;
            let trimmed = raw_vendor.trim();
            let vendor_id =
                u32::from_str_radix(trimmed.strip_prefix("0x").unwrap_or(trimmed), 16).ok()?;
            let driver = fs::read_to_string(dev_dir.join("uevent"))
                .ok()
                .and_then(|text| {
                    text.lines()
                        .find_map(|line| line.strip_prefix("DRIVER=").map(str::to_owned))
                });
            Some((name, DrmGpu { vendor_id, driver }))
        })
        .collect();
    cards.sort_by(|a, b| a.0.cmp(&b.0));
    cards.into_iter().map(|(_, gpu)| gpu).collect()
}

/// Reads `*.json` vendor/ICD files from `dirs` (in order, each directory sorted by file name).
pub fn read_vendor_jsons(dirs: &[&Path]) -> Vec<(PathBuf, String)> {
    let mut out = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else {
            continue;
        };
        let mut paths: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(OsStr::to_str) == Some("json"))
            .collect();
        paths.sort();
        for path in paths {
            if let Ok(text) = fs::read_to_string(&path) {
                out.push((path, text));
            }
        }
    }
    out
}

/// Environment variable names Ratrix injected into its own process at startup.
static INJECTED_ENV: OnceLock<Vec<&'static str>> = OnceLock::new();

/// Removes every variable named in `injected` from `cmd`'s environment.
pub fn scrub_env_vars(cmd: &mut Command, injected: &[&str]) {
    for key in injected {
        cmd.env_remove(key);
    }
}

/// Restores the user's original environment for a child process Ratrix spawns: removes any
/// variable Ratrix injected at startup (a no-op when nothing was injected, e.g. on Windows).
pub fn scrub_injected_env(cmd: &mut Command) -> &mut Command {
    if let Some(injected) = INJECTED_ENV.get() {
        scrub_env_vars(cmd, injected);
    }
    cmd
}

/// Applies the NVIDIA-only GLVND EGL vendor pin and Vulkan ICD pin (`VK_DRIVER_FILES`) to the
/// current process.
///
/// SAFETY-INVARIANT: must run strictly single-threaded at the top of `main()`, before the hardware
/// probe thread, Tokio, or GPUI start (the same contract as the `GPUI_DEVICE_ID` preference).
#[cfg(target_os = "linux")]
pub fn apply_linux_startup_env_guard() -> EglPinDecision {
    let gpus = read_drm_gpus_in(Path::new(LINUX_DRM_CLASS_DIR));
    let mut injected_vars = Vec::new();

    let egl_dirs: Vec<&Path> = GLVND_EGL_VENDOR_DIRS.iter().map(Path::new).collect();
    let egl_decision = decide_egl_vendor_pin(
        &gpus,
        std::env::var_os(EGL_VENDOR_FILES_ENV).as_deref(),
        std::env::var_os(EGL_VENDOR_DIRS_ENV).as_deref(),
        &read_vendor_jsons(&egl_dirs),
    );
    match &egl_decision {
        EglPinDecision::Apply(path) => {
            std::env::set_var(EGL_VENDOR_FILES_ENV, path);
            injected_vars.push(EGL_VENDOR_FILES_ENV);
            tracing::info!(
                vendor_json = %path.display(),
                "NVIDIA-only GPU set: pinned glvnd EGL vendor (skips Mesa EGL/libLLVM)"
            );
        }
        EglPinDecision::Skip(reason) => {
            tracing::debug!(?reason, "glvnd EGL vendor pin not applied");
        }
    }

    let vk_dirs: Vec<&Path> = VULKAN_ICD_DIRS.iter().map(Path::new).collect();
    let vk_decision = decide_vulkan_icd_pin(
        &gpus,
        std::env::var_os(VK_DRIVER_FILES_ENV).as_deref(),
        std::env::var_os(VK_ICD_FILENAMES_ENV).as_deref(),
        std::env::var_os(VK_ADD_DRIVER_FILES_ENV).as_deref(),
        &read_vendor_jsons(&vk_dirs),
        cfg!(target_pointer_width = "64"),
    );
    match &vk_decision {
        VulkanPinDecision::Apply(files) => {
            std::env::set_var(VK_DRIVER_FILES_ENV, files);
            injected_vars.push(VK_DRIVER_FILES_ENV);
            tracing::info!(
                vk_driver_files = %files,
                "NVIDIA-only GPU set: pinned Vulkan ICD via VK_DRIVER_FILES (skips lavapipe/libLLVM)"
            );
        }
        VulkanPinDecision::Skip(reason) => {
            tracing::debug!(?reason, "Vulkan ICD pin not applied");
        }
    }

    if !injected_vars.is_empty() {
        let _ = INJECTED_ENV.set(injected_vars);
    }
    egl_decision
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use tempfile::TempDir;

    use super::*;

    const NVIDIA_JSON: &str =
        r#"{ "file_format_version" : "1.0.0", "ICD" : { "library_path" : "libEGL_nvidia.so.0" } }"#;
    const MESA_JSON: &str =
        r#"{ "file_format_version" : "1.0.0", "ICD" : { "library_path" : "libEGL_mesa.so.0" } }"#;
    const NVIDIA_VK_ICD_JSON: &str = r#"{ "file_format_version" : "1.0.1", "ICD" : { "library_path" : "libGLX_nvidia.so.0", "api_version" : "1.4.357" } }"#;
    const NVIDIA_VK_ICD_32_JSON: &str = r#"{ "file_format_version" : "1.0.1", "ICD" : { "library_path" : "/usr/lib32/libGLX_nvidia.so.0", "api_version" : "1.4.357" } }"#;
    const LVP_VK_ICD_JSON: &str = r#"{ "file_format_version" : "1.0.1", "ICD" : { "library_path" : "libvulkan_lvp.so", "api_version" : "1.4.363" } }"#;

    fn gpu(vendor_id: u32, driver: &str) -> DrmGpu {
        DrmGpu {
            vendor_id,
            driver: Some(driver.to_owned()),
        }
    }

    fn jsons() -> Vec<(PathBuf, String)> {
        vec![
            (PathBuf::from("/x/10_nvidia.json"), NVIDIA_JSON.to_owned()),
            (PathBuf::from("/x/50_mesa.json"), MESA_JSON.to_owned()),
        ]
    }

    fn vk_jsons() -> Vec<(PathBuf, String)> {
        vec![
            (
                PathBuf::from("/vk/lvp_icd.json"),
                LVP_VK_ICD_JSON.to_owned(),
            ),
            (
                PathBuf::from("/vk/nvidia_icd.json"),
                NVIDIA_VK_ICD_JSON.to_owned(),
            ),
        ]
    }

    #[test]
    fn nvidia_proprietary_only_applies_pin_to_nvidia_vendor_json() {
        let gpus = [gpu(0x10de, "nvidia"), gpu(0x10de, "nvidia")];
        assert_eq!(
            decide_egl_vendor_pin(&gpus, None, None, &jsons()),
            EglPinDecision::Apply(PathBuf::from("/x/10_nvidia.json"))
        );
    }

    #[test]
    fn nvidia_proprietary_only_pins_vulkan_icd_and_skips_32bit_on_64bit_hosts() {
        let gpus = [gpu(0x10de, "nvidia")];
        assert_eq!(
            decide_vulkan_icd_pin(&gpus, None, None, None, &vk_jsons(), true),
            VulkanPinDecision::Apply("/vk/nvidia_icd.json".to_owned())
        );

        let multilib = vec![
            (
                PathBuf::from("/vk/lvp_icd.json"),
                LVP_VK_ICD_JSON.to_owned(),
            ),
            (
                PathBuf::from("/vk/nvidia_icd.i686.json"),
                NVIDIA_VK_ICD_32_JSON.to_owned(),
            ),
            (
                PathBuf::from("/vk/nvidia_icd.x86_64.json"),
                NVIDIA_VK_ICD_JSON.to_owned(),
            ),
        ];
        assert_eq!(
            decide_vulkan_icd_pin(&gpus, None, None, None, &multilib, true),
            VulkanPinDecision::Apply("/vk/nvidia_icd.x86_64.json".to_owned())
        );
    }

    #[test]
    fn vulkan_icd_pin_respects_user_overrides_and_skips_hybrid_or_non_nvidia() {
        let nv = [gpu(0x10de, "nvidia")];
        let user = OsString::from("/custom/icd.json");
        assert_eq!(
            decide_vulkan_icd_pin(&nv, Some(&user), None, None, &vk_jsons(), true),
            VulkanPinDecision::Skip(VulkanPinSkipReason::UserOverride)
        );
        assert_eq!(
            decide_vulkan_icd_pin(&nv, None, Some(&user), None, &vk_jsons(), true),
            VulkanPinDecision::Skip(VulkanPinSkipReason::UserOverride)
        );
        assert_eq!(
            decide_vulkan_icd_pin(&nv, None, None, Some(&user), &vk_jsons(), true),
            VulkanPinDecision::Skip(VulkanPinSkipReason::UserOverride)
        );

        let hybrid = [gpu(0x8086, "i915"), gpu(0x10de, "nvidia")];
        assert_eq!(
            decide_vulkan_icd_pin(&hybrid, None, None, None, &vk_jsons(), true),
            VulkanPinDecision::Skip(VulkanPinSkipReason::NotNvidiaProprietaryOnly)
        );
        assert_eq!(
            decide_vulkan_icd_pin(&[], None, None, None, &vk_jsons(), true),
            VulkanPinDecision::Skip(VulkanPinSkipReason::NoDrmGpus)
        );
        let lvp_only = vec![(
            PathBuf::from("/vk/lvp_icd.json"),
            LVP_VK_ICD_JSON.to_owned(),
        )];
        assert_eq!(
            decide_vulkan_icd_pin(&nv, None, None, None, &lvp_only, true),
            VulkanPinDecision::Skip(VulkanPinSkipReason::NvidiaIcdJsonMissing)
        );
    }

    #[test]
    fn hybrid_intel_or_amd_plus_nvidia_is_noop() {
        for other in [
            gpu(0x8086, "i915"),
            gpu(0x8086, "xe"),
            gpu(0x1002, "amdgpu"),
        ] {
            let gpus = [other, gpu(0x10de, "nvidia")];
            assert_eq!(
                decide_egl_vendor_pin(&gpus, None, None, &jsons()),
                EglPinDecision::Skip(EglPinSkipReason::NotNvidiaProprietaryOnly)
            );
        }
    }

    #[test]
    fn amd_or_intel_only_is_noop() {
        for gpus in [vec![gpu(0x1002, "amdgpu")], vec![gpu(0x8086, "i915")]] {
            assert_eq!(
                decide_egl_vendor_pin(&gpus, None, None, &jsons()),
                EglPinDecision::Skip(EglPinSkipReason::NotNvidiaProprietaryOnly)
            );
        }
    }

    #[test]
    fn nouveau_or_unknown_driver_is_noop() {
        let unknown = DrmGpu {
            vendor_id: 0x10de,
            driver: None,
        };
        for gpus in [vec![gpu(0x10de, "nouveau")], vec![unknown]] {
            assert_eq!(
                decide_egl_vendor_pin(&gpus, None, None, &jsons()),
                EglPinDecision::Skip(EglPinSkipReason::NotNvidiaProprietaryOnly)
            );
        }
    }

    #[test]
    fn user_glvnd_override_is_respected() {
        let gpus = [gpu(0x10de, "nvidia")];
        let user = OsString::from("/custom/vendor.json");
        assert_eq!(
            decide_egl_vendor_pin(&gpus, Some(&user), None, &jsons()),
            EglPinDecision::Skip(EglPinSkipReason::UserOverride)
        );
        assert_eq!(
            decide_egl_vendor_pin(&gpus, None, Some(&user), &jsons()),
            EglPinDecision::Skip(EglPinSkipReason::UserOverride)
        );
    }

    #[test]
    fn missing_nvidia_vendor_json_falls_back_safely() {
        let gpus = [gpu(0x10de, "nvidia")];
        let mesa_only = vec![(PathBuf::from("/x/50_mesa.json"), MESA_JSON.to_owned())];
        for candidates in [Vec::new(), mesa_only] {
            assert_eq!(
                decide_egl_vendor_pin(&gpus, None, None, &candidates),
                EglPinDecision::Skip(EglPinSkipReason::NvidiaVendorJsonMissing)
            );
        }
    }

    #[test]
    fn no_drm_gpus_is_noop() {
        assert_eq!(
            decide_egl_vendor_pin(&[], None, None, &jsons()),
            EglPinDecision::Skip(EglPinSkipReason::NoDrmGpus)
        );
    }

    #[test]
    fn vendor_json_detection_parses_library_path_not_file_name() {
        assert!(vendor_json_targets_nvidia(NVIDIA_JSON));
        assert!(vendor_json_targets_nvidia(
            r#"{"ICD":{"library_path":"/opt/nv/libEGL_nvidia.so.0"}}"#
        ));
        assert!(!vendor_json_targets_nvidia(MESA_JSON));
        assert!(!vendor_json_targets_nvidia("{ not json"));
        assert!(!vendor_json_targets_nvidia(r#"{"ICD":{}}"#));

        assert!(vulkan_icd_targets_nvidia(NVIDIA_VK_ICD_JSON));
        assert!(vulkan_icd_targets_nvidia(
            r#"{"ICD":{"library_path":"/usr/lib/x86_64-linux-gnu/libGLX_nvidia.so.0"}}"#
        ));
        assert!(!vulkan_icd_targets_nvidia(LVP_VK_ICD_JSON));
        assert!(!vulkan_icd_targets_nvidia("{ not json"));
    }

    #[test]
    fn reads_sysfs_cards_skipping_connectors_and_vendorless_devices() {
        let root = TempDir::new().expect("tempdir");
        let mk = |card: &str, vendor: Option<&str>, uevent: &str| {
            let dev = root.path().join(card).join("device");
            fs::create_dir_all(&dev).expect("mkdir");
            if let Some(v) = vendor {
                fs::write(dev.join("vendor"), v).expect("vendor");
            }
            fs::write(dev.join("uevent"), uevent).expect("uevent");
        };
        mk(
            "card1",
            Some("0x10de\n"),
            "DRIVER=nvidia\nPCI_ID=10DE:2187\n",
        );
        mk("card0", Some("0x8086\n"), "DRIVER=i915\n");
        mk("card0-DP-1", Some("0x8086\n"), "DRIVER=i915\n");
        mk("card2", None, "DRIVER=simple-framebuffer\n");
        mk("renderD128", Some("0x10de\n"), "DRIVER=nvidia\n");

        assert_eq!(
            read_drm_gpus_in(root.path()),
            vec![gpu(0x8086, "i915"), gpu(0x10de, "nvidia")]
        );
        assert!(read_drm_gpus_in(&root.path().join("missing")).is_empty());
    }

    #[test]
    fn reads_vendor_jsons_in_directory_order() {
        let etc = TempDir::new().expect("tempdir");
        let share = TempDir::new().expect("tempdir");
        fs::write(share.path().join("50_mesa.json"), MESA_JSON).expect("write");
        fs::write(share.path().join("10_nvidia.json"), NVIDIA_JSON).expect("write");
        fs::write(share.path().join("README"), "ignored").expect("write");
        fs::write(etc.path().join("05_local.json"), MESA_JSON).expect("write");

        let found = read_vendor_jsons(&[etc.path(), share.path()]);
        let names: Vec<_> = found
            .iter()
            .map(|(p, _)| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["05_local.json", "10_nvidia.json", "50_mesa.json"]);
    }

    #[test]
    fn scrub_removes_injected_vars_from_child_command() {
        let mut cmd = Command::new("true");
        scrub_env_vars(&mut cmd, &[EGL_VENDOR_FILES_ENV, VK_DRIVER_FILES_ENV]);
        let mut removed: Vec<_> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_owned())
            .collect();
        removed.sort();
        assert_eq!(
            removed,
            [
                OsString::from(VK_DRIVER_FILES_ENV),
                OsString::from(EGL_VENDOR_FILES_ENV),
            ]
        );

        let mut untouched = Command::new("true");
        scrub_env_vars(&mut untouched, &[]);
        assert_eq!(untouched.get_envs().count(), 0);
    }
}
