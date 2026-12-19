//! Linux NVIDIA-only startup environment guard (P01 `T1-2`).
//!
//! GPUI's wgpu renderer creates both a Vulkan and a GL (EGL) instance. glvnd's `libEGL.so.1`
//! then loads *every* vendor listed under `glvnd/egl_vendor.d`, so on a proprietary-NVIDIA
//! machine Mesa's `libEGL_mesa` → `libgallium` → `libLLVM` (~100 MiB RSS) is mapped although
//! Mesa cannot drive any GPU there. libwebrtc's VA-API probe reaches the same glvnd path via
//! `nvidia-vaapi-driver`.
//!
//! When — and only when — every DRM GPU is NVIDIA (`0x10de`) bound to the proprietary `nvidia`
//! kernel driver, Ratrix pins glvnd to the NVIDIA EGL vendor JSON via the documented
//! `__EGL_VENDOR_LIBRARY_FILENAMES` variable. Nouveau is excluded (Mesa *is* its hardware EGL),
//! as are hybrid and non-NVIDIA systems, and a user-provided glvnd override always wins.
//!
//! Child processes Ratrix spawns itself (updater, `xdg-open`, terminals) get the variable
//! removed again via [`scrub_injected_env`], so they see the user's original environment.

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

/// PCI vendor ID of NVIDIA.
pub const NVIDIA_PCI_VENDOR_ID: u32 = 0x10de;
/// Kernel driver name of the proprietary NVIDIA module.
pub const NVIDIA_PROPRIETARY_DRIVER: &str = "nvidia";

/// glvnd's default vendor-JSON search directories, in its lookup order.
pub const GLVND_EGL_VENDOR_DIRS: [&str; 2] =
    ["/etc/glvnd/egl_vendor.d", "/usr/share/glvnd/egl_vendor.d"];

#[cfg(target_os = "linux")]
const LINUX_DRM_CLASS_DIR: &str = "/sys/class/drm";
const NVIDIA_EGL_LIBRARY_PREFIX: &str = "libEGL_nvidia";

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

/// Returns `true` when `gpus` is non-empty and every entry is NVIDIA on the proprietary driver.
pub fn is_nvidia_proprietary_only(gpus: &[DrmGpu]) -> bool {
    !gpus.is_empty()
        && gpus.iter().all(|gpu| {
            gpu.vendor_id == NVIDIA_PCI_VENDOR_ID
                && gpu.driver.as_deref() == Some(NVIDIA_PROPRIETARY_DRIVER)
        })
}

/// Returns `true` when a glvnd vendor JSON's `library_path` names the NVIDIA EGL library.
pub fn vendor_json_targets_nvidia(json_text: &str) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(json_text) else {
        return false;
    };
    value
        .get("ICD")
        .and_then(|icd| icd.get("library_path"))
        .and_then(serde_json::Value::as_str)
        .and_then(|lib| Path::new(lib).file_name())
        .and_then(OsStr::to_str)
        .is_some_and(|name| name.starts_with(NVIDIA_EGL_LIBRARY_PREFIX))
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

/// Reads `*.json` vendor files from `dirs` (in order, each directory sorted by file name).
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

/// Applies the NVIDIA-only EGL vendor pin to the current process.
///
/// SAFETY-INVARIANT: must run strictly single-threaded at the top of `main()`, before the hardware
/// probe thread, Tokio, or GPUI start (the same contract as the `GPUI_DEVICE_ID` preference).
#[cfg(target_os = "linux")]
pub fn apply_linux_startup_env_guard() -> EglPinDecision {
    let gpus = read_drm_gpus_in(Path::new(LINUX_DRM_CLASS_DIR));
    let dirs: Vec<&Path> = GLVND_EGL_VENDOR_DIRS.iter().map(Path::new).collect();
    let decision = decide_egl_vendor_pin(
        &gpus,
        std::env::var_os(EGL_VENDOR_FILES_ENV).as_deref(),
        std::env::var_os(EGL_VENDOR_DIRS_ENV).as_deref(),
        &read_vendor_jsons(&dirs),
    );
    match &decision {
        EglPinDecision::Apply(path) => {
            std::env::set_var(EGL_VENDOR_FILES_ENV, path);
            let _ = INJECTED_ENV.set(vec![EGL_VENDOR_FILES_ENV]);
            tracing::info!(
                vendor_json = %path.display(),
                "NVIDIA-only GPU set: pinned glvnd EGL vendor (skips Mesa EGL/libLLVM)"
            );
        }
        EglPinDecision::Skip(reason) => {
            tracing::debug!(?reason, "glvnd EGL vendor pin not applied");
        }
    }
    decision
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

    #[test]
    fn nvidia_proprietary_only_applies_pin_to_nvidia_vendor_json() {
        let gpus = [gpu(0x10de, "nvidia"), gpu(0x10de, "nvidia")];
        assert_eq!(
            decide_egl_vendor_pin(&gpus, None, None, &jsons()),
            EglPinDecision::Apply(PathBuf::from("/x/10_nvidia.json"))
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
        scrub_env_vars(&mut cmd, &[EGL_VENDOR_FILES_ENV]);
        let removed: Vec<_> = cmd
            .get_envs()
            .filter(|(_, v)| v.is_none())
            .map(|(k, _)| k.to_owned())
            .collect();
        assert_eq!(removed, [OsString::from(EGL_VENDOR_FILES_ENV)]);

        let mut untouched = Command::new("true");
        scrub_env_vars(&mut untouched, &[]);
        assert_eq!(untouched.get_envs().count(), 0);
    }
}
