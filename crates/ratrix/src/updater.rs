//! Distribution-aware adaptive update notifier, ETag-cached GitHub Release checker,
//! and interactive terminal confirmation launcher.

use std::{
    env, fs,
    io::Write as _,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use ratrix::update_verify::{
    atomic_swap_with_rollback, configured_verifying_key, extract_expected_sha256,
    validate_release_download_url, verify_checksums_signature, verify_file_sha256,
    MAX_CHECKSUM_FILE_BYTES, MAX_SIGNATURE_FILE_BYTES, MAX_UPDATE_ASSET_BYTES,
};
use ratrix_ui::shell::{
    UpdateDownloadStage, UpdateUiBridge, UpdateUiCommand, UpdateUiEvent, UpdateUiStatus,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::prefs::{load_rtc_prefs, save_rtc_prefs};

/// GitHub Releases API endpoint for the latest Ratrix release.
pub const GITHUB_LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/M-K-B-Solutions/Ratrix/releases/latest";

/// Default Flatpak application ID used when `FLATPAK_ID` is unset.
pub const DEFAULT_FLATPAK_ID: &str = "io.github.m_k_b_solutions.Ratrix";

/// Builds the `flatpak update <id>` command using `FLATPAK_ID` or [`DEFAULT_FLATPAK_ID`].
pub fn flatpak_update_command(flatpak_id: Option<&str>) -> String {
    let resolved = flatpak_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .unwrap_or(DEFAULT_FLATPAK_ID);
    format!("flatpak update {resolved}")
}

/// Minimum interval between automatic network checks (24 hours).
pub const UPDATE_CHECK_INTERVAL_SECS: u64 = 24 * 60 * 60;

/// Delay before the automatic startup update check runs, so first-frame startup stays I/O-free.
pub const AUTO_UPDATE_STARTUP_DELAY: Duration = Duration::from_secs(15);

/// Operating system an update action is built for. Passed explicitly so both branches are
/// unit-testable from either host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetOs {
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    Linux,
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    Windows,
}

impl TargetOs {
    #[cfg(target_os = "linux")]
    pub const fn current() -> Self {
        Self::Linux
    }

    #[cfg(target_os = "windows")]
    pub const fn current() -> Self {
        Self::Windows
    }
}

/// What `[UPDATE]` does, beyond the UI copying the update command to the clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateLaunch {
    /// Open a terminal that runs the command after the user confirms.
    Terminal(String),
    /// Open a fixed URL in the default browser. Nothing is executed.
    OpenUrl(&'static str),
}

/// Human-facing page for the latest release; the manual update path on Windows.
pub const GITHUB_LATEST_RELEASE_PAGE_URL: &str =
    "https://github.com/M-K-B-Solutions/Ratrix/releases/latest";

/// Inno Setup uninstall registry subkey written by `assets/windows/ratrix.iss`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_INNO_UNINSTALL_SUBKEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Uninstall\io.github.m_k_b_solutions.Ratrix_is1";

/// Inno Setup uninstaller filename dropped beside `ratrix.exe`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const WINDOWS_UNINSTALLER_FILENAME: &str = "unins000.exe";

/// Installation scope for the Windows Inno Setup installer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub enum WindowsInstallScope {
    PerUser,
    AllUsers,
}

/// Detected installation source used to tailor the update command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InstallMethod {
    GitSource {
        repo_dir: PathBuf,
    },
    // Package-manager variants are only constructed by the Linux `probe_system_package`.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    Apt,
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    Dnf,
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    PacmanAur,
    Flatpak,
    Nix,
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    AppImage {
        path: PathBuf,
    },
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    WindowsInstaller {
        scope: WindowsInstallScope,
    },
    #[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
    WindowsPortable,
    StandaloneBinary,
}

impl InstallMethod {
    /// Human-readable label shown in `Settings -> General`.
    pub fn label(&self) -> &'static str {
        match self {
            Self::GitSource { .. } => "Git Source",
            Self::Apt => "APT (Debian/Ubuntu)",
            Self::Dnf => "DNF (Fedora)",
            Self::PacmanAur => "Pacman / AUR",
            Self::Flatpak => "Flatpak",
            Self::Nix => "Nix",
            Self::AppImage { .. } => "AppImage",
            Self::WindowsInstaller {
                scope: WindowsInstallScope::PerUser,
            } => "Windows Installer",
            Self::WindowsInstaller {
                scope: WindowsInstallScope::AllUsers,
            } => "Windows Installer (All Users)",
            Self::WindowsPortable => "Windows Portable",
            Self::StandaloneBinary => "Standalone Binary",
        }
    }

    /// Returns `true` only when Ratrix was installed via the Windows Inno Setup installer,
    /// which creates a Start Menu shortcut carrying `io.github.m_k_b_solutions.Ratrix` as its `AppUserModelID`.
    pub fn uses_registered_windows_aumid(&self) -> bool {
        matches!(self, Self::WindowsInstaller { .. })
    }

    /// Returns `true` when this install method supports signed in-app download + verification.
    pub fn supports_in_app_download(&self, os: TargetOs) -> bool {
        self.supports_in_app_download_at(os, env::current_exe().ok().as_deref())
    }

    /// Deterministic variant of [`Self::supports_in_app_download`] parameterized by the running
    /// executable path so writable vs. non-writable Linux standalone targets are unit-testable.
    pub fn supports_in_app_download_at(&self, os: TargetOs, exe_path: Option<&Path>) -> bool {
        match (self, os) {
            (Self::WindowsInstaller { .. } | Self::WindowsPortable, TargetOs::Windows)
            | (Self::AppImage { .. }, TargetOs::Linux) => true,
            (Self::StandaloneBinary, TargetOs::Linux) => exe_path
                .filter(|p| !p.as_os_str().is_empty())
                .is_some_and(is_linux_standalone_target_writable),
            _ => false,
        }
    }

    /// Exact shell command to update Ratrix for this installation method.
    pub fn update_command(&self) -> String {
        self.update_command_for(TargetOs::current())
    }

    /// Action taken when the user clicks `[UPDATE]` on `os`.
    pub fn launch_action_for(&self, os: TargetOs) -> UpdateLaunch {
        match (self, os) {
            (Self::StandaloneBinary, TargetOs::Windows)
            | (Self::WindowsInstaller { .. }, _)
            | (Self::WindowsPortable, _)
            | (Self::AppImage { .. }, _) => UpdateLaunch::OpenUrl(GITHUB_LATEST_RELEASE_PAGE_URL),
            _ => UpdateLaunch::Terminal(self.update_command_for(os)),
        }
    }

    /// Resolves the GitHub Release asset filename matching this install method and OS.
    ///
    /// Accepts `"v0.4.7"` or `"0.4.7"` and normalizes to `"v0.4.7"`. Returns `None` for
    /// invalid/prerelease tags or package-manager/source installs managed outside release assets.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn release_asset_name_for(&self, tag: &str, os: TargetOs) -> Option<String> {
        let normalized = parse_semver(tag).map(|(ma, mi, pa)| format!("v{ma}.{mi}.{pa}"))?;
        match (self, os) {
            (Self::WindowsInstaller { .. }, TargetOs::Windows) => {
                Some(format!("ratrix-{normalized}-x86_64-windows-setup.exe"))
            }
            (Self::WindowsPortable | Self::StandaloneBinary, TargetOs::Windows) => {
                Some(format!("ratrix-{normalized}-x86_64-pc-windows-msvc.zip"))
            }
            (Self::AppImage { .. }, TargetOs::Linux) => {
                Some(format!("Ratrix-{normalized}-x86_64.AppImage"))
            }
            (Self::StandaloneBinary, TargetOs::Linux) => {
                Some(format!("ratrix-{normalized}-x86_64-linux.tar.gz"))
            }
            _ => None,
        }
    }

    /// [`Self::update_command`] for an explicit target OS.
    pub fn update_command_for(&self, os: TargetOs) -> String {
        match self {
            Self::GitSource { repo_dir } => {
                let cd = match os {
                    TargetOs::Linux => format!("cd {}", shell_quote_path(repo_dir)),
                    // cmd.exe does not treat `'` as a quote, and needs `/d` to change drives.
                    // `"` cannot occur in a Windows path, so no escaping is needed.
                    TargetOs::Windows => format!("cd /d \"{}\"", repo_dir.display()),
                };
                format!("{cd} && git fetch --tags && git pull --ff-only && cargo build --release --locked")
            }
            Self::Apt => "sudo apt update && sudo apt install --only-upgrade ratrix".to_owned(),
            Self::Dnf => "sudo dnf upgrade ratrix".to_owned(),
            Self::PacmanAur => "yay -Syu ratrix-bin".to_owned(),
            Self::Flatpak => flatpak_update_command(env::var("FLATPAK_ID").ok().as_deref()),
            Self::Nix => "nix profile upgrade ratrix".to_owned(),
            Self::AppImage { .. } | Self::WindowsInstaller { .. } | Self::WindowsPortable => {
                GITHUB_LATEST_RELEASE_PAGE_URL.to_owned()
            }
            Self::StandaloneBinary => match os {
                TargetOs::Linux => {
                    "curl -fsSL https://raw.githubusercontent.com/M-K-B-Solutions/Ratrix/main/assets/linux/install.sh | bash"
                        .to_owned()
                }
                // Standalone fallback on Windows opens the release page.
                TargetOs::Windows => GITHUB_LATEST_RELEASE_PAGE_URL.to_owned(),
            },
        }
    }
}

/// Persisted `ETag` and 24-hour throttle cache stored at `$XDG_CACHE_HOME/ratrix/update_check.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct UpdateCheckCache {
    #[serde(default)]
    pub etag: Option<String>,
    #[serde(default)]
    pub last_checked_epoch: u64,
    #[serde(default)]
    pub latest_tag: Option<String>,
    #[serde(default)]
    pub release_url: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GitHubReleasePayload {
    #[serde(default)]
    tag_name: String,
    #[serde(default)]
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
}

/// Quotes a filesystem path safely for POSIX `sh`/`bash`.
pub fn shell_quote_path(path: &Path) -> String {
    shell_quote_str(&path.to_string_lossy())
}

/// Single-quotes an arbitrary string safely for POSIX `sh`/`bash`.
pub fn shell_quote_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len() + 2);
    out.push('\'');
    for ch in raw.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

/// Parses a strict `MAJOR.MINOR.PATCH` semantic version (optional leading `v`/`V`).
/// Rejects draft/pre-release suffixes (`-alpha`, `+build`, etc.) and invalid components.
pub fn parse_semver(raw: &str) -> Option<(u64, u64, u64)> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);

    if stripped.is_empty() || stripped.contains('-') || stripped.contains('+') {
        return None;
    }

    let mut parts = stripped.split('.');
    let major = parts.next()?.parse::<u64>().ok()?;
    let minor = parts.next()?.parse::<u64>().ok()?;
    let patch = parts.next()?.parse::<u64>().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some((major, minor, patch))
}

/// Returns `Some("vX.Y.Z")` if `latest_tag` is a valid semver strictly greater than `current_version`.
pub fn is_newer_version(latest_tag: &str, current_version: &str) -> Option<String> {
    let latest = parse_semver(latest_tag)?;
    let current = parse_semver(current_version)?;
    if latest > current {
        Some(format!("v{}.{}.{}", latest.0, latest.1, latest.2))
    } else {
        None
    }
}

/// Resolves `(available_version, release_url)` from cached or fetched release metadata.
/// Guarantees both fields are `None` unless `latest_tag` is strictly newer than `current_version`.
pub fn resolve_available_update(
    latest_tag: Option<&str>,
    release_url: Option<&str>,
    current_version: &str,
) -> (Option<String>, Option<String>) {
    match latest_tag.and_then(|tag| is_newer_version(tag, current_version)) {
        Some(avail) => (
            Some(avail),
            release_url
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .map(str::to_owned),
        ),
        None => (None, None),
    }
}

/// Hydrates `available_version` and `release_url` on `status` from `cache`,
/// clearing both if the cached tag is not strictly newer than `status.current_version`.
pub fn hydrate_update_status_from_cache(status: &mut UpdateUiStatus, cache: &UpdateCheckCache) {
    let (avail, url) = resolve_available_update(
        cache.latest_tag.as_deref(),
        cache.release_url.as_deref(),
        &status.current_version,
    );
    status.available_version = avail;
    status.release_url = url;
}

/// Detects the current installation method using runtime executable/env inspection.
pub fn detect_install_method() -> InstallMethod {
    let exe_path = env::current_exe().ok();
    let cur_dir = env::current_dir().ok();
    let flatpak_id = env::var("FLATPAK_ID").ok();
    let appimage_path = env::var_os("APPIMAGE")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    detect_install_method_for_os(
        TargetOs::current(),
        exe_path.as_deref(),
        cur_dir.as_deref(),
        flatpak_id.as_deref(),
        appimage_path.as_deref(),
        probe_system_package,
        probe_windows_installer,
    )
}

/// Pure, deterministic Linux wrapper around [`detect_install_method_for_os`] for unit testing.
#[cfg_attr(not(test), allow(dead_code))]
pub fn detect_install_method_with<F>(
    exe_path: Option<&Path>,
    current_dir: Option<&Path>,
    flatpak_id: Option<&str>,
    pkg_probe: F,
) -> InstallMethod
where
    F: Fn(&Path) -> Option<InstallMethod>,
{
    detect_install_method_for_os(
        TargetOs::Linux,
        exe_path,
        current_dir,
        flatpak_id,
        None,
        pkg_probe,
        |_| None,
    )
}

/// Pure, deterministic core of [`detect_install_method`] parameterized by OS and probes.
pub fn detect_install_method_for_os<FL, FW>(
    os: TargetOs,
    exe_path: Option<&Path>,
    current_dir: Option<&Path>,
    flatpak_id: Option<&str>,
    appimage_path: Option<&Path>,
    linux_pkg_probe: FL,
    windows_installer_probe: FW,
) -> InstallMethod
where
    FL: Fn(&Path) -> Option<InstallMethod>,
    FW: Fn(&Path) -> Option<WindowsInstallScope>,
{
    for candidate in [exe_path, current_dir].into_iter().flatten() {
        if let Some(repo_dir) = find_git_cargo_root(candidate) {
            return InstallMethod::GitSource { repo_dir };
        }
    }

    match os {
        TargetOs::Linux => {
            if flatpak_id.is_some_and(|id| !id.trim().is_empty()) {
                return InstallMethod::Flatpak;
            }
            if let Some(path) = appimage_path.filter(|p| !p.as_os_str().is_empty()) {
                return InstallMethod::AppImage {
                    path: path.to_path_buf(),
                };
            }
            if let Some(exe) = exe_path {
                if exe.starts_with("/nix/store") {
                    return InstallMethod::Nix;
                }
                if is_system_install_prefix(exe) {
                    if let Some(pkg) = linux_pkg_probe(exe) {
                        return pkg;
                    }
                }
            }
            InstallMethod::StandaloneBinary
        }
        TargetOs::Windows => {
            if let Some(exe) = exe_path {
                if let Some(scope) = windows_installer_probe(exe) {
                    return InstallMethod::WindowsInstaller { scope };
                }
            }
            InstallMethod::WindowsPortable
        }
    }
}

#[cfg(any(target_os = "windows", test))]
fn normalize_windows_dir_for_compare(raw: &str) -> String {
    let mut s = raw.trim().trim_matches('"').to_owned();
    if let Some(stripped) = s.strip_prefix(r"\\?\").or_else(|| s.strip_prefix("//?/")) {
        s = stripped.to_owned();
    }
    let normalized = s.replace('/', "\\");
    normalized.trim_end_matches('\\').to_ascii_lowercase()
}

/// Pure, deterministic Windows Inno Setup installer detection.
///
/// Compares the running executable's directory against HKCU/HKLM `InstallLocation` entries first
/// so a separate portable copy is never misclassified as installed when an installer copy also
/// exists elsewhere on disk. Falls back to checking for a sibling `unins000.exe`.
#[cfg(any(target_os = "windows", test))]
pub fn detect_windows_installer_with(
    exe_path: Option<&Path>,
    hkcu_install_loc: Option<&str>,
    hklm_install_loc: Option<&str>,
    has_uninstaller_sibling: bool,
    program_files_dirs: &[&str],
) -> Option<WindowsInstallScope> {
    let exe_dir = exe_path.and_then(|p| {
        let s = p.to_string_lossy();
        let trimmed = s.trim_end_matches(['\\', '/']);
        let idx = trimmed.rfind(['\\', '/'])?;
        Some(trimmed[..idx].to_owned())
    })?;
    let exe_norm = normalize_windows_dir_for_compare(&exe_dir);
    if exe_norm.is_empty() {
        return None;
    }

    if hkcu_install_loc
        .map(normalize_windows_dir_for_compare)
        .is_some_and(|loc| !loc.is_empty() && loc == exe_norm)
    {
        return Some(WindowsInstallScope::PerUser);
    }
    if hklm_install_loc
        .map(normalize_windows_dir_for_compare)
        .is_some_and(|loc| !loc.is_empty() && loc == exe_norm)
    {
        return Some(WindowsInstallScope::AllUsers);
    }
    if has_uninstaller_sibling {
        let under_program_files = program_files_dirs.iter().any(|pf| {
            let pf_norm = normalize_windows_dir_for_compare(pf);
            !pf_norm.is_empty()
                && (exe_norm == pf_norm
                    || exe_norm
                        .strip_prefix(&pf_norm)
                        .is_some_and(|rest| rest.starts_with('\\')))
        });
        return Some(if under_program_files {
            WindowsInstallScope::AllUsers
        } else {
            WindowsInstallScope::PerUser
        });
    }
    None
}

/// Returns `true` only for paths inside system package-manager install prefixes.
///
/// Guards `dpkg`/`rpm`/`pacman` probing so local/dev/cargo binaries never spawn subprocesses.
fn is_system_install_prefix(exe: &Path) -> bool {
    let path = exe.to_string_lossy();
    [
        "/usr/bin/",
        "/usr/local/bin/",
        "/usr/sbin/",
        "/usr/local/sbin/",
        "/opt/",
    ]
    .iter()
    .any(|prefix| path.starts_with(prefix))
}

fn find_git_cargo_root(start: &Path) -> Option<PathBuf> {
    for dir in start.ancestors() {
        if dir.join(".git").exists() && dir.join("Cargo.toml").is_file() {
            return Some(dir.to_path_buf());
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn probe_system_package(exe: &Path) -> Option<InstallMethod> {
    let exe_str = exe.to_string_lossy();
    if ratrix::startup_env::scrub_injected_env(&mut Command::new("dpkg"))
        .args(["-S", exe_str.as_ref()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Some(InstallMethod::Apt);
    }
    if ratrix::startup_env::scrub_injected_env(&mut Command::new("rpm"))
        .args(["-qf", exe_str.as_ref()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Some(InstallMethod::Dnf);
    }
    if ratrix::startup_env::scrub_injected_env(&mut Command::new("pacman"))
        .args(["-Qo", exe_str.as_ref()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
    {
        return Some(InstallMethod::PacmanAur);
    }
    None
}

#[cfg(target_os = "windows")]
fn probe_system_package(_exe: &Path) -> Option<InstallMethod> {
    None
}

#[cfg(target_os = "linux")]
fn probe_windows_installer(_exe: &Path) -> Option<WindowsInstallScope> {
    None
}

#[cfg(target_os = "windows")]
fn probe_windows_installer(exe: &Path) -> Option<WindowsInstallScope> {
    use winreg::{
        enums::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE},
        RegKey,
    };

    let read_install_location = |hive| -> Option<String> {
        RegKey::predef(hive)
            .open_subkey(WINDOWS_INNO_UNINSTALL_SUBKEY)
            .ok()
            .and_then(|key| key.get_value::<String, _>("InstallLocation").ok())
    };
    let hkcu_loc = read_install_location(HKEY_CURRENT_USER);
    let hklm_loc = read_install_location(HKEY_LOCAL_MACHINE);
    let has_uninstaller = exe
        .parent()
        .is_some_and(|dir| dir.join(WINDOWS_UNINSTALLER_FILENAME).is_file());
    let pf = env::var("ProgramFiles").ok();
    let pf86 = env::var("ProgramFiles(x86)").ok();
    let mut pf_refs: Vec<&str> = Vec::new();
    if let Some(v) = pf.as_deref() {
        pf_refs.push(v);
    }
    if let Some(v) = pf86.as_deref() {
        pf_refs.push(v);
    }
    detect_windows_installer_with(
        Some(exe),
        hkcu_loc.as_deref(),
        hklm_loc.as_deref(),
        has_uninstaller,
        &pf_refs,
    )
}

/// Returns `true` when `exe_path`'s parent directory exists and is writable by the current user.
///
/// Uses an ephemeral temp file probe rather than mode bits alone so ACLs, read-only mounts,
/// and effective UID/GID are accurately respected without leaving any file behind.
#[cfg(target_os = "linux")]
fn is_linux_standalone_target_writable(exe_path: &Path) -> bool {
    let Some(parent) = exe_path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return false;
    };
    if !parent.is_dir() {
        return false;
    }
    tempfile::Builder::new()
        .prefix(".ratrix-write-probe-")
        .tempfile_in(parent)
        .is_ok()
}

#[cfg(not(target_os = "linux"))]
fn is_linux_standalone_target_writable(_exe_path: &Path) -> bool {
    false
}

/// Resolves `$XDG_DATA_HOME` (or platform data fallback, e.g. `~/.local/share`).
#[cfg(target_os = "linux")]
fn resolve_xdg_data_dir() -> PathBuf {
    env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::data_dir)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("/tmp"))
                .join(".local")
                .join("share")
        })
}

/// Resolves `$XDG_CACHE_HOME/ratrix/update_check.json` (or platform cache fallback).
pub fn resolve_update_cache_path() -> PathBuf {
    let base = env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::cache_dir)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("ratrix").join("update_check.json")
}

/// Returns `true` when the 24-hour cache window is still fresh and `force` is `false`.
pub fn should_skip_network_check(cache: &UpdateCheckCache, now_epoch: u64, force: bool) -> bool {
    !force
        && cache.last_checked_epoch > 0
        && now_epoch.saturating_sub(cache.last_checked_epoch) < UPDATE_CHECK_INTERVAL_SECS
}

fn load_update_cache(path: &Path) -> UpdateCheckCache {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<UpdateCheckCache>(&bytes).ok())
        .unwrap_or_default()
}

fn save_update_cache(path: &Path, cache: &UpdateCheckCache) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if let Ok(json) = serde_json::to_vec_pretty(cache) {
        let tmp = path.with_extension("json.tmp");
        if fs::write(&tmp, json).is_ok() {
            let _ = fs::rename(&tmp, path);
        }
    }
}

fn current_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parses a GitHub Releases HTTP response (`304 Not Modified` or `200 OK`) into an updated cache.
pub fn parse_github_release_response(
    status: u16,
    headers_raw: &str,
    body: &str,
    prev_cache: &UpdateCheckCache,
    now_epoch: u64,
) -> Result<UpdateCheckCache, String> {
    if status == 304 {
        let mut next = prev_cache.clone();
        next.last_checked_epoch = now_epoch;
        if let Some(etag) = extract_header_ci(headers_raw, "etag") {
            next.etag = Some(etag);
        }
        return Ok(next);
    }

    if !(200..300).contains(&status) {
        return Err(format!("GitHub Releases returned HTTP {status}"));
    }

    let payload: GitHubReleasePayload =
        serde_json::from_str(body).map_err(|e| format!("Invalid release JSON: {e}"))?;

    let mut next = UpdateCheckCache {
        etag: extract_header_ci(headers_raw, "etag").or_else(|| prev_cache.etag.clone()),
        last_checked_epoch: now_epoch,
        latest_tag: prev_cache.latest_tag.clone(),
        release_url: prev_cache.release_url.clone(),
    };

    if !payload.draft && !payload.prerelease && parse_semver(&payload.tag_name).is_some() {
        next.latest_tag = Some(payload.tag_name);
        if !payload.html_url.trim().is_empty() {
            next.release_url = Some(payload.html_url);
        }
    }

    Ok(next)
}

fn extract_header_ci(headers_raw: &str, name: &str) -> Option<String> {
    for line in headers_raw.lines() {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case(name) {
                let val = v.trim();
                if !val.is_empty() {
                    return Some(val.to_owned());
                }
            }
        }
    }
    None
}

/// Builds a [`Command`] for a helper process that must not show a console of its own.
/// Release `ratrix.exe` uses the GUI subsystem, so without `CREATE_NO_WINDOW` Windows
/// allocates a visible console for every console child such as `curl.exe`.
fn background_command(program: &str) -> Command {
    let mut cmd = Command::new(program);
    ratrix::startup_env::scrub_injected_env(&mut cmd);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Checks GitHub Releases using `curl` with `ETag` and 24-hour cache throttling.
pub fn check_for_updates_sync(
    cache_path: &Path,
    current_version: &str,
    force: bool,
) -> Result<(Option<String>, Option<String>), String> {
    let now_epoch = current_epoch_secs();
    let cache = load_update_cache(cache_path);

    if should_skip_network_check(&cache, now_epoch, force) {
        return Ok(resolve_available_update(
            cache.latest_tag.as_deref(),
            cache.release_url.as_deref(),
            current_version,
        ));
    }

    let mut cmd = background_command("curl");
    cmd.args([
        "-sS",
        "-i",
        "--max-time",
        "10",
        "--connect-timeout",
        "5",
        "-H",
        "Accept: application/vnd.github+json",
        "-H",
        &format!("User-Agent: ratrix/{current_version}"),
    ]);
    if let Some(etag) = cache.etag.as_deref() {
        cmd.args(["-H", &format!("If-None-Match: {etag}")]);
    }
    cmd.arg(GITHUB_LATEST_RELEASE_URL);

    let output = cmd
        .output()
        .map_err(|e| format!("Update check unavailable: {e}"))?;
    if !output.status.success() {
        return Err("Update check failed (offline or rate-limited)".to_owned());
    }

    let raw = String::from_utf8_lossy(&output.stdout);
    let (headers_raw, body) = split_http_headers_and_body(&raw);
    let status = parse_http_status(headers_raw)
        .ok_or_else(|| "Unable to parse HTTP status from release check".to_owned())?;

    let updated = parse_github_release_response(status, headers_raw, body, &cache, now_epoch)?;
    save_update_cache(cache_path, &updated);

    Ok(resolve_available_update(
        updated.latest_tag.as_deref(),
        updated.release_url.as_deref(),
        current_version,
    ))
}

fn split_http_headers_and_body(raw: &str) -> (&str, &str) {
    // Handle optional HTTP proxy/redirect blocks by taking the final header block before body.
    if let Some(idx) = raw.find("\r\n\r\n") {
        (&raw[..idx], &raw[idx + 4..])
    } else if let Some(idx) = raw.find("\n\n") {
        (&raw[..idx], &raw[idx + 2..])
    } else {
        (raw, "")
    }
}

fn parse_http_status(headers_raw: &str) -> Option<u16> {
    let first_line = headers_raw.lines().next()?;
    let code_str = first_line.split_whitespace().nth(1)?;
    code_str.parse::<u16>().ok()
}

/// Builds the interactive shell script displayed in the user's terminal emulator.
/// Never auto-executes the update command; requires pressing `Enter` (or `Ctrl+C` to cancel).
#[cfg(test)]
pub fn build_interactive_update_shell_script(cmd: &str) -> String {
    build_interactive_update_shell_script_with_meta(cmd, env!("CARGO_PKG_VERSION"), None, "Release")
}

/// Builds a monochrome, step-organized interactive update shell script with release metadata.
/// Respects `NO_COLOR` and non-TTY stdout safely, and keeps `read -r` strictly before `eval`.
#[cfg(any(target_os = "linux", test))]
pub fn build_interactive_update_shell_script_with_meta(
    cmd: &str,
    current_version: &str,
    target_version: Option<&str>,
    package_format: &str,
) -> String {
    let quoted_cmd = shell_quote_str(cmd);
    let version_line = match target_version.map(str::trim).filter(|v| !v.is_empty()) {
        Some(target) => format!("{current_version} -> {target}"),
        None => format!("{current_version} -> latest"),
    };
    let quoted_ver = shell_quote_str(&version_line);
    let quoted_fmt = shell_quote_str(package_format);
    format!(
        "RATRIX_CMD={quoted_cmd}\n\
         RATRIX_VER={quoted_ver}\n\
         RATRIX_FMT={quoted_fmt}\n\
         if [ -z \"${{NO_COLOR:-}}\" ] && [ -t 1 ]; then _b='\\033[1m'; _d='\\033[2m'; _r='\\033[0m'; else _b=''; _d=''; _r=''; fi\n\
         printf '\\n%b+----------------------------------------------------------+%b\\n' \"$_d\" \"$_r\"\n\
         printf '%b|%b  %bRATRIX UPDATER%b\\n' \"$_d\" \"$_r\" \"$_b\" \"$_r\"\n\
         printf '%b|%b  Version : %s\\n' \"$_d\" \"$_r\" \"$RATRIX_VER\"\n\
         printf '%b|%b  Format  : %s\\n' \"$_d\" \"$_r\" \"$RATRIX_FMT\"\n\
         printf '%b+----------------------------------------------------------+%b\\n\\n' \"$_d\" \"$_r\"\n\
         printf '%b[1/4] Preparing%b\\n' \"$_b\" \"$_r\"\n\
         printf '  The following command has been copied to your clipboard:\\n\\n'\n\
         printf '    %s\\n\\n' \"$RATRIX_CMD\"\n\
         printf '  Press [Enter] to run it now, or [Ctrl+C] to cancel: '\n\
         IFS= read -r _ratrix_confirm\n\
         printf '\\n%b[2/4] Downloading / Verifying%b\\n' \"$_b\" \"$_r\"\n\
         printf '  Executing update command...\\n\\n'\n\
         printf '%b[3/4] Installing%b\\n' \"$_b\" \"$_r\"\n\
         eval \"$RATRIX_CMD\"\n\
         _ratrix_rc=$?\n\
         printf '\\n%b[4/4] Done%b\\n' \"$_b\" \"$_r\"\n\
         if [ \"$_ratrix_rc\" -eq 0 ]; then\n\
           printf '  %b[OK]%b Update finished (exit 0).\\n' \"$_b\" \"$_r\"\n\
         else\n\
           printf '  %b[ERR]%b Update failed (exit %s). Review the output above.\\n' \"$_b\" \"$_r\" \"$_ratrix_rc\"\n\
         fi\n\
         printf '\\n  Press [Enter] to close...' \n\
         IFS= read -r _ratrix_close\n\
         exit \"$_ratrix_rc\""
    )
}

/// Maps a terminal emulator binary name/path to its CLI args for running `sh -c <shell_script>`.
#[cfg(any(target_os = "linux", test))]
pub fn terminal_launch_args(term_bin: &str, shell_script: &str) -> Vec<String> {
    let base = Path::new(term_bin)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(term_bin);

    match base {
        "kitty" | "foot" | "gnome-terminal" => vec![
            "--".to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            shell_script.to_owned(),
        ],
        "wezterm" => vec![
            "start".to_owned(),
            "--".to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            shell_script.to_owned(),
        ],
        "xfce4-terminal" => vec![
            "-x".to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            shell_script.to_owned(),
        ],
        // konsole, alacritty, xterm, and generic $TERMINAL
        _ => vec![
            "-e".to_owned(),
            "sh".to_owned(),
            "-c".to_owned(),
            shell_script.to_owned(),
        ],
    }
}

#[cfg(target_os = "linux")]
fn find_executable_in_path(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    if candidate.components().count() > 1 {
        return candidate.is_file().then(|| candidate.to_path_buf());
    }
    let path_var = env::var_os("PATH")?;
    for dir in env::split_paths(&path_var) {
        let full = dir.join(name);
        if full.is_file() {
            return Some(full);
        }
    }
    None
}

/// Launches the user's preferred terminal emulator with an interactive confirmation prompt.
/// Returns `true` if a terminal emulator was spawned, or `false` if none was found.
#[cfg(target_os = "linux")]
pub fn launch_terminal_with_confirmation(
    cmd: &str,
    current_version: &str,
    target_version: Option<&str>,
    package_format: &str,
) -> bool {
    let shell_script = build_interactive_update_shell_script_with_meta(
        cmd,
        current_version,
        target_version,
        package_format,
    );
    let mut candidates: Vec<String> = Vec::new();
    if let Ok(term_env) = env::var("TERMINAL") {
        let trimmed = term_env.trim();
        if !trimmed.is_empty() {
            candidates.push(trimmed.to_owned());
        }
    }
    for fallback in [
        "konsole",
        "kitty",
        "alacritty",
        "foot",
        "wezterm",
        "gnome-terminal",
        "xfce4-terminal",
        "xterm",
    ] {
        if !candidates.iter().any(|c| c == fallback) {
            candidates.push(fallback.to_owned());
        }
    }

    for term in candidates {
        if let Some(exe) = find_executable_in_path(&term) {
            let args = terminal_launch_args(&term, &shell_script);
            if ratrix::startup_env::scrub_injected_env(&mut Command::new(&exe))
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .is_ok()
            {
                return true;
            }
        }
    }
    false
}

#[cfg(any(target_os = "windows", test))]
const WINDOWS_UPDATE_CMD_ENV: &str = "RATRIX_UPDATE_CMD";

#[cfg(any(target_os = "windows", test))]
struct WindowsTerminalLaunch {
    args: Vec<String>,
    envs: Vec<(&'static str, String)>,
}

/// Strips any `cmd.exe` metacharacters from display metadata embedded in the Windows prompt line.
#[cfg(any(target_os = "windows", test))]
fn sanitize_windows_meta(raw: &str) -> String {
    raw.chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || " .-_>/()".contains(*ch))
        .collect()
}

/// Builds the `cmd.exe` invocation for the Windows confirmation prompt.
///
/// `cmd` never appears on the command line, which two `cmd.exe` instances parse: text there
/// containing `&&`, `|`, `>` etc. would run before the `pause`. It travels in an environment
/// variable instead. `!VAR!` (delayed expansion) is substituted after operators are parsed, so
/// `echo` prints it literally, and after the `pause` a child `cmd.exe /C` parses and runs it.
#[cfg(test)]
fn windows_terminal_launch(cmd: &str) -> WindowsTerminalLaunch {
    windows_terminal_launch_with_meta(cmd, None, None, None)
}

#[cfg(any(target_os = "windows", test))]
fn windows_terminal_launch_with_meta(
    cmd: &str,
    current_version: Option<&str>,
    target_version: Option<&str>,
    package_format: Option<&str>,
) -> WindowsTerminalLaunch {
    let var = WINDOWS_UPDATE_CMD_ENV;
    let ver_line = match (
        current_version.map(sanitize_windows_meta),
        target_version.map(sanitize_windows_meta),
    ) {
        (Some(cur), Some(tgt)) if !cur.is_empty() && !tgt.is_empty() => format!("{cur} - {tgt}"),
        (Some(cur), _) if !cur.is_empty() => format!("{cur} - latest"),
        _ => "latest".to_owned(),
    };
    let fmt_line = package_format
        .map(sanitize_windows_meta)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Release".to_owned());
    let prompt_cmd = format!(
        "echo ============================================================ & echo   RATRIX UPDATER & echo   Version : {ver_line} & echo   Format  : {fmt_line} & echo ============================================================ & echo. & echo [1/3] Preparing & echo   Command copied to clipboard: & echo   !{var}! & echo. & pause & echo. & echo [2/3] Running update... & cmd.exe /C !{var}! & echo. & echo [3/3] Done (exit !ERRORLEVEL!)."
    );
    WindowsTerminalLaunch {
        args: [
            "/C",
            "start",
            "Ratrix Update",
            "cmd.exe",
            "/V:ON",
            "/K",
            &prompt_cmd,
        ]
        .map(str::to_owned)
        .to_vec(),
        envs: vec![(var, cmd.to_owned())],
    }
}

#[cfg(target_os = "windows")]
pub fn launch_terminal_with_confirmation(
    cmd: &str,
    current_version: &str,
    target_version: Option<&str>,
    package_format: &str,
) -> bool {
    let launch = windows_terminal_launch_with_meta(
        cmd,
        Some(current_version),
        target_version,
        Some(package_format),
    );
    background_command("cmd.exe")
        .args(&launch.args)
        .envs(launch.envs)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

/// Opens `url` in the default browser. Returns `true` if the opener was spawned.
fn open_url_in_browser(url: &str) -> bool {
    #[cfg(target_os = "linux")]
    let opener = "xdg-open";
    #[cfg(target_os = "windows")]
    let opener = "explorer.exe";

    ratrix::startup_env::scrub_injected_env(&mut Command::new(opener))
        .arg(url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .is_ok()
}

fn launch_update(
    action: &UpdateLaunch,
    current_version: &str,
    target_version: Option<&str>,
    package_format: &str,
) -> bool {
    match action {
        UpdateLaunch::Terminal(cmd) => {
            launch_terminal_with_confirmation(cmd, current_version, target_version, package_format)
        }
        UpdateLaunch::OpenUrl(url) => open_url_in_browser(url),
    }
}

/// Builds the HTTPS GitHub Releases asset download URL for `tag` and `filename`.
pub fn release_download_url(tag: &str, filename: &str) -> String {
    format!("https://github.com/M-K-B-Solutions/Ratrix/releases/download/{tag}/{filename}")
}

/// Resolves the local staging directory for in-app signed update downloads.
pub fn resolve_update_staging_dir() -> PathBuf {
    let base = env::var_os("XDG_CACHE_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(dirs::cache_dir)
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    base.join("ratrix").join("updates")
}

/// Builds silent Inno Setup upgrade flags matching the detected install scope.
///
/// Includes `/RATRIX_RELAUNCH` so `assets/windows/ratrix.iss`'s silent relaunch `[Run]` entry
/// restarts Ratrix only for in-app updates (never for headless CI/admin silent installs).
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub fn windows_installer_silent_args_with_relaunch(
    scope: WindowsInstallScope,
    relaunch: bool,
) -> Vec<&'static str> {
    let scope_flag = match scope {
        WindowsInstallScope::PerUser => "/CURRENTUSER",
        WindowsInstallScope::AllUsers => "/ALLUSERS",
    };
    let mut args = vec!["/VERYSILENT", "/SUPPRESSMSGBOXES", "/NORESTART", scope_flag];
    if relaunch {
        args.push("/RATRIX_RELAUNCH");
    }
    args
}

/// Update handoff executed in `main()` strictly AFTER `StoreInstanceLock` is dropped,
/// preventing the newly launched executable or Windows silent installer from racing the old lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostExitUpdateAction {
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    LaunchWindowsInstaller {
        installer_path: PathBuf,
        expected_sha256: String,
        scope: WindowsInstallScope,
        relaunch: bool,
    },
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    RelaunchExecutable { path: PathBuf },
}

/// Shared slot written by the updater actor before `RequestAppQuit` and consumed after exit.
pub type PostExitActionSlot = Arc<Mutex<Option<PostExitUpdateAction>>>;

/// Executes the deferred post-exit update handoff after `StoreInstanceLock` has been released.
pub fn execute_post_exit_action(action: PostExitUpdateAction) {
    match action {
        #[cfg(target_os = "windows")]
        PostExitUpdateAction::LaunchWindowsInstaller {
            installer_path,
            expected_sha256,
            scope,
            relaunch,
        } => {
            if let Err(err) = verify_file_sha256(&installer_path, &expected_sha256) {
                tracing::error!(
                    path = %installer_path.display(),
                    %err,
                    "Refusing to launch staged installer after post-exit checksum re-check failed"
                );
                return;
            }
            let args = windows_installer_silent_args_with_relaunch(scope, relaunch);
            if let Err(err) =
                ratrix::startup_env::scrub_injected_env(&mut Command::new(&installer_path))
                    .args(&args)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
            {
                tracing::error!(
                    path = %installer_path.display(),
                    %err,
                    "Failed launching staged Windows installer after exit"
                );
            }
        }
        #[cfg(target_os = "linux")]
        PostExitUpdateAction::RelaunchExecutable { path } => {
            if let Err(err) = ratrix::startup_env::scrub_injected_env(&mut Command::new(&path))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                tracing::error!(
                    path = %path.display(),
                    %err,
                    "Failed relaunching updated executable after exit"
                );
            }
        }
        #[allow(unreachable_patterns)]
        _ => {}
    }
}

#[derive(Debug, Clone)]
struct StagedVerifiedUpdate {
    version: String,
    staged_path: PathBuf,
    expected_sha256: String,
}

enum DownloadWorkerMsg {
    Stage(UpdateDownloadStage),
    Ready(StagedVerifiedUpdate),
    Failed(String),
}

fn build_update_http_client(current_version: &str) -> Result<reqwest::Client, String> {
    let policy = reqwest::redirect::Policy::custom(|attempt| {
        if attempt.previous().len() >= 10 {
            return attempt.error("Too many redirects while downloading update");
        }
        if let Err(err) = validate_release_download_url(attempt.url().as_str()) {
            return attempt.error(err);
        }
        attempt.follow()
    });
    reqwest::Client::builder()
        .user_agent(format!("ratrix/{current_version}"))
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(300))
        .redirect(policy)
        .build()
        .map_err(|e| format!("Failed initializing update HTTP client: {e}"))
}

async fn download_bounded_bytes(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, String> {
    validate_release_download_url(url).map_err(|e| e.to_string())?;
    let mut resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Failed downloading {url}: {e}"))?;
    if !resp.status().is_success() {
        return Err(format!(
            "Download failed with HTTP {} for {url}",
            resp.status()
        ));
    }
    if let Some(len) = resp.content_length() {
        if len > max_bytes as u64 {
            return Err(format!(
                "Metadata file exceeds size limit ({len} > {max_bytes} bytes)"
            ));
        }
    }
    let mut out = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| format!("Error reading response body: {e}"))?
    {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            return Err(format!(
                "Metadata file exceeds size limit ({max_bytes} bytes)"
            ));
        }
        out.extend_from_slice(&chunk);
    }
    Ok(out)
}

async fn run_signed_download_worker(
    current_version: String,
    tag: String,
    asset_name: String,
    staging_root: PathBuf,
    verifying_key: ed25519_dalek::VerifyingKey,
    tx: tokio::sync::mpsc::Sender<DownloadWorkerMsg>,
) {
    let client = match build_update_http_client(&current_version) {
        Ok(c) => c,
        Err(err) => {
            let _ = tx.send(DownloadWorkerMsg::Failed(err)).await;
            return;
        }
    };

    let _ = tx
        .send(DownloadWorkerMsg::Stage(
            UpdateDownloadStage::FetchingManifest,
        ))
        .await;

    let sums_url = release_download_url(&tag, "SHA256SUMS.txt");
    let sig_url = release_download_url(&tag, "SHA256SUMS.txt.sig");
    let sums_bytes = match download_bounded_bytes(&client, &sums_url, MAX_CHECKSUM_FILE_BYTES).await
    {
        Ok(b) => b,
        Err(err) => {
            let _ = tx.send(DownloadWorkerMsg::Failed(err)).await;
            return;
        }
    };
    let sig_bytes = match download_bounded_bytes(&client, &sig_url, MAX_SIGNATURE_FILE_BYTES).await
    {
        Ok(b) => b,
        Err(err) => {
            let _ = tx.send(DownloadWorkerMsg::Failed(err)).await;
            return;
        }
    };

    let _ = tx
        .send(DownloadWorkerMsg::Stage(
            UpdateDownloadStage::VerifyingSignature,
        ))
        .await;
    let sig_text = match std::str::from_utf8(&sig_bytes) {
        Ok(s) => s,
        Err(_) => {
            let _ = tx
                .send(DownloadWorkerMsg::Failed(
                    "Invalid UTF-8 in SHA256SUMS.txt.sig".to_owned(),
                ))
                .await;
            return;
        }
    };
    if let Err(err) = verify_checksums_signature(&sums_bytes, sig_text, &verifying_key) {
        let _ = tx.send(DownloadWorkerMsg::Failed(err.to_string())).await;
        return;
    }

    let sums_text = match std::str::from_utf8(&sums_bytes) {
        Ok(s) => s,
        Err(_) => {
            let _ = tx
                .send(DownloadWorkerMsg::Failed(
                    "Invalid UTF-8 in SHA256SUMS.txt".to_owned(),
                ))
                .await;
            return;
        }
    };
    let expected_sha256 = match extract_expected_sha256(sums_text, &asset_name) {
        Ok(h) => h,
        Err(err) => {
            let _ = tx.send(DownloadWorkerMsg::Failed(err.to_string())).await;
            return;
        }
    };

    let tag_dir = staging_root.join(&tag);
    if let Err(err) = fs::create_dir_all(&tag_dir) {
        let _ = tx
            .send(DownloadWorkerMsg::Failed(format!(
                "Failed creating staging dir {}: {err}",
                tag_dir.display()
            )))
            .await;
        return;
    }
    let part_path = tag_dir.join(format!("{asset_name}.part"));
    let final_path = tag_dir.join(&asset_name);

    let asset_url = release_download_url(&tag, &asset_name);
    if let Err(err) = validate_release_download_url(&asset_url) {
        let _ = tx.send(DownloadWorkerMsg::Failed(err.to_string())).await;
        return;
    }

    let mut resp = match client.get(&asset_url).send().await {
        Ok(r) => r,
        Err(err) => {
            let _ = tx
                .send(DownloadWorkerMsg::Failed(format!(
                    "Failed downloading {asset_name}: {err}"
                )))
                .await;
            return;
        }
    };
    if !resp.status().is_success() {
        let _ = tx
            .send(DownloadWorkerMsg::Failed(format!(
                "Download failed with HTTP {} for {asset_name}",
                resp.status()
            )))
            .await;
        return;
    }
    let total_bytes = resp.content_length();
    if let Some(len) = total_bytes {
        if len > MAX_UPDATE_ASSET_BYTES {
            let _ = tx
                .send(DownloadWorkerMsg::Failed(format!(
                    "Update asset exceeds size limit ({len} > {MAX_UPDATE_ASSET_BYTES} bytes)"
                )))
                .await;
            return;
        }
    }

    let mut file = match fs::File::create(&part_path) {
        Ok(f) => f,
        Err(err) => {
            let _ = tx
                .send(DownloadWorkerMsg::Failed(format!(
                    "Failed creating temp file {}: {err}",
                    part_path.display()
                )))
                .await;
            return;
        }
    };

    let mut hasher = Sha256::new();
    let mut downloaded_bytes: u64 = 0;
    let start = Instant::now();
    let mut last_emit = Instant::now() - Duration::from_millis(200);

    loop {
        let chunk = match resp.chunk().await {
            Ok(Some(c)) => c,
            Ok(None) => break,
            Err(err) => {
                let _ = fs::remove_file(&part_path);
                let _ = tx
                    .send(DownloadWorkerMsg::Failed(format!(
                        "Download interrupted: {err}"
                    )))
                    .await;
                return;
            }
        };
        downloaded_bytes = downloaded_bytes.saturating_add(chunk.len() as u64);
        if downloaded_bytes > MAX_UPDATE_ASSET_BYTES {
            let _ = fs::remove_file(&part_path);
            let _ = tx
                .send(DownloadWorkerMsg::Failed(format!(
                    "Update asset exceeds size limit ({MAX_UPDATE_ASSET_BYTES} bytes)"
                )))
                .await;
            return;
        }
        hasher.update(&chunk);
        if let Err(err) = file.write_all(&chunk) {
            let _ = fs::remove_file(&part_path);
            let _ = tx
                .send(DownloadWorkerMsg::Failed(format!(
                    "Disk write failed: {err}"
                )))
                .await;
            return;
        }

        if last_emit.elapsed() >= Duration::from_millis(100) {
            last_emit = Instant::now();
            let elapsed_secs = start.elapsed().as_secs_f64();
            let bytes_per_sec = if elapsed_secs >= 0.1 {
                Some((downloaded_bytes as f64 / elapsed_secs) as u64)
            } else {
                None
            };
            let eta_secs = match (total_bytes, bytes_per_sec) {
                (Some(total), Some(bps)) if bps > 0 && total >= downloaded_bytes => {
                    Some((total - downloaded_bytes) / bps)
                }
                _ => None,
            };
            let _ = tx
                .send(DownloadWorkerMsg::Stage(UpdateDownloadStage::Downloading {
                    asset_name: asset_name.clone(),
                    downloaded_bytes,
                    total_bytes,
                    bytes_per_sec,
                    eta_secs,
                }))
                .await;
        }
    }

    if let Err(err) = file.flush().and_then(|()| file.sync_all()) {
        let _ = fs::remove_file(&part_path);
        let _ = tx
            .send(DownloadWorkerMsg::Failed(format!(
                "Failed flushing downloaded update: {err}"
            )))
            .await;
        return;
    }
    drop(file);

    let _ = tx
        .send(DownloadWorkerMsg::Stage(
            UpdateDownloadStage::VerifyingChecksum,
        ))
        .await;
    let actual_sha256 = ratrix::update_verify::bytes_to_lower_hex(&hasher.finalize());
    if actual_sha256 != expected_sha256 {
        let _ = fs::remove_file(&part_path);
        let _ = tx
            .send(DownloadWorkerMsg::Failed(format!(
                "SHA-256 mismatch for {asset_name} (expected {expected_sha256}, got {actual_sha256})"
            )))
            .await;
        return;
    }

    if let Err(err) = fs::rename(&part_path, &final_path) {
        let _ = fs::remove_file(&part_path);
        let _ = tx
            .send(DownloadWorkerMsg::Failed(format!(
                "Failed finalizing staged update: {err}"
            )))
            .await;
        return;
    }

    let _ = tx
        .send(DownloadWorkerMsg::Ready(StagedVerifiedUpdate {
            version: tag,
            staged_path: final_path,
            expected_sha256,
        }))
        .await;
}

#[cfg(target_os = "linux")]
const LINUX_ICON_SIZES: &[u32] = &[16, 24, 32, 48, 64, 128, 256, 512];

/// Rejects any `tar -tzvf` entry whose POSIX file-type indicator is not regular file (`-`) or
/// directory (`d`), blocking symlinks (`l`), hardlinks (`h`), device nodes (`b`/`c`), FIFOs (`p`),
/// and sockets (`s`).
#[cfg(target_os = "linux")]
fn validate_tar_listing_line(line: &str) -> Result<(), String> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return Ok(());
    }
    match trimmed.chars().next() {
        Some('-' | 'd') => Ok(()),
        Some(kind) => Err(format!(
            "Refusing to extract unsafe tar entry type '{kind}': {trimmed}"
        )),
        None => Ok(()),
    }
}

/// Rejects absolute paths, `..` traversal components, root prefixes, and NUL bytes in tar entry
/// paths returned by `tar -tzf`.
#[cfg(target_os = "linux")]
fn validate_tar_entry_path(raw: &str) -> Result<(), String> {
    use std::path::Component;

    let entry = raw.trim_end_matches(['\r', '\n']);
    if entry.is_empty() {
        return Ok(());
    }
    if entry.contains('\0') {
        return Err("Refusing to extract tar entry containing NUL byte".to_owned());
    }
    if entry.starts_with('/') {
        return Err(format!(
            "Refusing to extract absolute tar entry path: {entry}"
        ));
    }
    for comp in Path::new(entry).components() {
        match comp {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!(
                    "Refusing to extract unsafe tar entry path: {entry}"
                ));
            }
            Component::CurDir | Component::Normal(_) => {}
        }
    }
    Ok(())
}

/// Validates all members of a `.tar.gz` archive before extraction.
#[cfg(target_os = "linux")]
fn validate_tar_gz_entries(archive_path: &Path) -> Result<(), String> {
    let verbose = background_command("tar")
        .args(["-tzvf"])
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed inspecting update archive with tar: {e}"))?;
    if !verbose.status.success() {
        let stderr = String::from_utf8_lossy(&verbose.stderr);
        return Err(format!(
            "Invalid or corrupt update archive (tar -tzvf failed): {}",
            stderr.trim()
        ));
    }
    let verbose_text = String::from_utf8(verbose.stdout)
        .map_err(|_| "Update archive listing contains invalid UTF-8".to_owned())?;
    for line in verbose_text.lines() {
        validate_tar_listing_line(line)?;
    }

    let names = background_command("tar")
        .args(["-tzf"])
        .arg(archive_path)
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed listing update archive entries with tar: {e}"))?;
    if !names.status.success() {
        let stderr = String::from_utf8_lossy(&names.stderr);
        return Err(format!(
            "Invalid or corrupt update archive (tar -tzf failed): {}",
            stderr.trim()
        ));
    }
    let names_text = String::from_utf8(names.stdout)
        .map_err(|_| "Update archive entry path contains invalid UTF-8".to_owned())?;
    for line in names_text.lines() {
        validate_tar_entry_path(line)?;
    }
    Ok(())
}

/// Extracts a validated `.tar.gz` archive into `extract_dir`.
#[cfg(target_os = "linux")]
fn extract_tar_gz_safely(archive_path: &Path, extract_dir: &Path) -> Result<(), String> {
    validate_tar_gz_entries(archive_path)?;
    let output = background_command("tar")
        .args(["-xzf"])
        .arg(archive_path)
        .arg("-C")
        .arg(extract_dir)
        .args(["--no-same-owner", "--no-same-permissions"])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("Failed extracting update archive with tar: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "Failed extracting update archive: {}",
            stderr.trim()
        ));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn is_regular_file(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_file())
}

/// Locates the extracted release root directory containing a regular `ratrix` binary
/// (supports both flat archives and single top-level directory archives).
#[cfg(target_os = "linux")]
fn locate_extracted_release_root(extract_dir: &Path) -> Result<PathBuf, String> {
    if is_regular_file(&extract_dir.join("ratrix")) {
        return Ok(extract_dir.to_path_buf());
    }
    let entries = fs::read_dir(extract_dir)
        .map_err(|e| format!("Failed reading extracted archive directory: {e}"))?;
    for entry in entries.flatten() {
        let cand = entry.path();
        if cand.is_dir() && is_regular_file(&cand.join("ratrix")) {
            return Ok(cand);
        }
    }
    Err("Extracted update archive does not contain a 'ratrix' binary.".to_owned())
}

#[cfg(target_os = "linux")]
fn copy_file_atomic(src: &Path, dst: &Path, mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let parent = dst
        .parent()
        .ok_or_else(|| format!("Target path has no parent directory: {}", dst.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed creating directory {}: {e}", parent.display()))?;
    let file_name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ratrix-file");
    let tmp_path = parent.join(format!(".{file_name}.ratrix-tmp.{}", std::process::id()));
    let mut reader = fs::File::open(src)
        .map_err(|e| format!("Failed opening source file {}: {e}", src.display()))?;
    let mut writer = fs::File::create(&tmp_path)
        .map_err(|e| format!("Failed creating temp file {}: {e}", tmp_path.display()))?;
    if let Err(err) = std::io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
        drop(writer);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed writing temp file {}: {err}",
            tmp_path.display()
        ));
    }
    drop(writer);
    let mut perms = fs::metadata(&tmp_path)
        .map_err(|e| format!("Failed reading temp file metadata: {e}"))?
        .permissions();
    perms.set_mode(mode);
    if let Err(err) = fs::set_permissions(&tmp_path, perms) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed setting permissions on {}: {err}",
            tmp_path.display()
        ));
    }
    if let Err(err) = fs::rename(&tmp_path, dst) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed replacing {}: {err}", dst.display()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn write_bytes_atomic(dst: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;

    let parent = dst
        .parent()
        .ok_or_else(|| format!("Target path has no parent directory: {}", dst.display()))?;
    fs::create_dir_all(parent)
        .map_err(|e| format!("Failed creating directory {}: {e}", parent.display()))?;
    let file_name = dst
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ratrix-file");
    let tmp_path = parent.join(format!(".{file_name}.ratrix-tmp.{}", std::process::id()));
    let mut writer = fs::File::create(&tmp_path)
        .map_err(|e| format!("Failed creating temp file {}: {e}", tmp_path.display()))?;
    if let Err(err) = writer.write_all(bytes).and_then(|()| writer.sync_all()) {
        drop(writer);
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed writing temp file {}: {err}",
            tmp_path.display()
        ));
    }
    drop(writer);
    let mut perms = fs::metadata(&tmp_path)
        .map_err(|e| format!("Failed reading temp file metadata: {e}"))?
        .permissions();
    perms.set_mode(mode);
    if let Err(err) = fs::set_permissions(&tmp_path, perms) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!(
            "Failed setting permissions on {}: {err}",
            tmp_path.display()
        ));
    }
    if let Err(err) = fs::rename(&tmp_path, dst) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Failed replacing {}: {err}", dst.display()));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn rewrite_desktop_exec_line(content: &str, target_exe: &Path) -> String {
    let target_str = target_exe.to_string_lossy();
    let had_trailing_newline = content.ends_with('\n');
    let mut lines: Vec<String> = content
        .lines()
        .map(|line| {
            if line == "Exec=ratrix" {
                format!("Exec={target_str}")
            } else {
                line.to_owned()
            }
        })
        .collect();
    let mut out = lines.join("\n");
    if had_trailing_newline || !lines.is_empty() {
        out.push('\n');
    }
    lines.clear();
    out
}

#[cfg(target_os = "linux")]
fn install_linux_desktop_and_icons(release_root: &Path, target_exe: &Path, data_dir: &Path) {
    let apps_dir = data_dir.join("applications");
    let icon_theme_dir = data_dir.join("icons").join("hicolor");

    let desktop_src = release_root.join("assets/linux/dev.ratrix.Ratrix.desktop");
    let mut updated_desktop = false;
    if is_regular_file(&desktop_src) {
        match fs::read_to_string(&desktop_src) {
            Ok(content) => {
                let rewritten = rewrite_desktop_exec_line(&content, target_exe);
                let desktop_dst = apps_dir.join("dev.ratrix.Ratrix.desktop");
                if let Err(err) = write_bytes_atomic(&desktop_dst, rewritten.as_bytes(), 0o644) {
                    tracing::warn!(path = %desktop_dst.display(), %err, "Failed updating desktop entry during self-update");
                } else {
                    updated_desktop = true;
                }
            }
            Err(err) => {
                tracing::warn!(path = %desktop_src.display(), %err, "Failed reading desktop entry from update archive");
            }
        }
    }

    let icons_dir = release_root.join("assets/icons");
    let mut updated_icons = false;
    if icons_dir.is_dir() {
        let svg_src = icons_dir.join("ratrix.svg");
        if is_regular_file(&svg_src) {
            let svg_dst = icon_theme_dir.join("scalable/apps/ratrix.svg");
            if let Err(err) = copy_file_atomic(&svg_src, &svg_dst, 0o644) {
                tracing::warn!(path = %svg_dst.display(), %err, "Failed updating SVG icon during self-update");
            } else {
                updated_icons = true;
            }
        }
        for size in LINUX_ICON_SIZES {
            let png_src = icons_dir.join(format!("ratrix-{size}.png"));
            if is_regular_file(&png_src) {
                let png_dst = icon_theme_dir.join(format!("{size}x{size}/apps/ratrix.png"));
                if let Err(err) = copy_file_atomic(&png_src, &png_dst, 0o644) {
                    tracing::warn!(path = %png_dst.display(), %err, "Failed updating {size}px icon during self-update");
                } else {
                    updated_icons = true;
                }
            }
        }
    }

    if updated_desktop && apps_dir.is_dir() {
        let _ = background_command("update-desktop-database")
            .arg(&apps_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    if updated_icons && icon_theme_dir.is_dir() {
        let _ = background_command("gtk-update-icon-cache")
            .args(["-f", "-t"])
            .arg(&icon_theme_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Removes the finalized staged asset and its parent version directory when empty.
#[cfg(target_os = "linux")]
fn remove_staged_asset_and_version_dir(staged_path: &Path) {
    let _ = fs::remove_file(staged_path);
    if let Some(parent) = staged_path.parent() {
        let is_version_dir = parent
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|name| parse_semver(name).is_some());
        if is_version_dir {
            remove_part_files_in_dir(parent);
            let _ = fs::remove_dir(parent);
        }
    }
}

/// Extracts, validates, and atomically installs a verified Linux standalone `.tar.gz` update.
#[cfg(target_os = "linux")]
fn apply_verified_linux_standalone(
    staged: &StagedVerifiedUpdate,
    target_exe: &Path,
    data_dir: &Path,
) -> Result<Option<PostExitUpdateAction>, String> {
    use std::os::unix::fs::PermissionsExt;

    let target_parent = target_exe.parent().ok_or_else(|| {
        format!(
            "Target executable has no parent directory: {}",
            target_exe.display()
        )
    })?;
    if !target_parent.is_dir() {
        return Err(format!(
            "Target executable parent directory does not exist: {}",
            target_parent.display()
        ));
    }

    let staging_parent = staged
        .staged_path
        .parent()
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or_else(resolve_update_staging_dir);
    let extract_dir = tempfile::Builder::new()
        .prefix(".ratrix-extract-")
        .tempdir_in(&staging_parent)
        .map_err(|e| {
            format!(
                "Failed creating temporary extraction directory in {}: {e}",
                staging_parent.display()
            )
        })?;

    extract_tar_gz_safely(&staged.staged_path, extract_dir.path())?;
    let release_root = locate_extracted_release_root(extract_dir.path())?;
    let bin_src = release_root.join("ratrix");

    let target_name = target_exe
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("ratrix");
    let sibling_stage = target_parent.join(format!(".{target_name}.update-{}", std::process::id()));
    let backup_path = target_parent.join(format!("{target_name}.bak"));

    let mut reader = fs::File::open(&bin_src)
        .map_err(|e| format!("Failed opening extracted binary {}: {e}", bin_src.display()))?;
    let mut writer = fs::File::create(&sibling_stage).map_err(|e| {
        format!(
            "Failed creating staged sibling binary {}: {e}",
            sibling_stage.display()
        )
    })?;
    if let Err(err) = std::io::copy(&mut reader, &mut writer).and_then(|_| writer.sync_all()) {
        drop(writer);
        let _ = fs::remove_file(&sibling_stage);
        return Err(format!(
            "Failed staging updated binary beside {}: {err}",
            target_exe.display()
        ));
    }
    drop(writer);

    let mut perms = fs::metadata(&sibling_stage)
        .map_err(|e| format!("Failed reading staged binary metadata: {e}"))?
        .permissions();
    perms.set_mode(0o755);
    if let Err(err) = fs::set_permissions(&sibling_stage, perms) {
        let _ = fs::remove_file(&sibling_stage);
        return Err(format!("Failed marking updated binary executable: {err}"));
    }

    if let Err(err) = atomic_swap_with_rollback(target_exe, &sibling_stage, &backup_path) {
        let _ = fs::remove_file(&sibling_stage);
        return Err(err);
    }

    install_linux_desktop_and_icons(&release_root, target_exe, data_dir);

    // Ensure temp extraction directory is removed before removing the version staging dir.
    drop(extract_dir);
    remove_staged_asset_and_version_dir(&staged.staged_path);

    Ok(Some(PostExitUpdateAction::RelaunchExecutable {
        path: target_exe.to_path_buf(),
    }))
}

/// Applies a verified staged update and returns an optional post-exit handoff action.
///
/// When `Ok(Some(action))` is returned, the caller stores `action` and quits the app so
/// `main()` drops `StoreInstanceLock` strictly before spawning the installer or new executable.
fn apply_verified_update_sync(
    install_method: &InstallMethod,
    staged: &StagedVerifiedUpdate,
) -> Result<Option<PostExitUpdateAction>, String> {
    // TOCTOU protection: re-verify the staged file digest right before executing/swapping it.
    verify_file_sha256(&staged.staged_path, &staged.expected_sha256).map_err(|e| e.to_string())?;

    match install_method {
        #[cfg(target_os = "windows")]
        InstallMethod::WindowsInstaller { scope } => {
            Ok(Some(PostExitUpdateAction::LaunchWindowsInstaller {
                installer_path: staged.staged_path.clone(),
                expected_sha256: staged.expected_sha256.clone(),
                scope: *scope,
                relaunch: true,
            }))
        }
        #[cfg(target_os = "windows")]
        InstallMethod::WindowsPortable => {
            ratrix::startup_env::scrub_injected_env(&mut Command::new("explorer.exe"))
                .arg(format!("/select,{}", staged.staged_path.display()))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Failed revealing staged archive: {e}"))?;
            Ok(None)
        }
        #[cfg(target_os = "linux")]
        InstallMethod::AppImage { path } => {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = fs::metadata(&staged.staged_path)
                .map_err(|e| format!("Failed reading staged AppImage metadata: {e}"))?
                .permissions();
            perms.set_mode(0o755);
            fs::set_permissions(&staged.staged_path, perms)
                .map_err(|e| format!("Failed marking staged AppImage executable: {e}"))?;

            let backup_path = path.with_extension("AppImage.bak");
            atomic_swap_with_rollback(path, &staged.staged_path, &backup_path)?;
            remove_staged_asset_and_version_dir(&staged.staged_path);
            Ok(Some(PostExitUpdateAction::RelaunchExecutable {
                path: path.clone(),
            }))
        }
        #[cfg(target_os = "linux")]
        InstallMethod::StandaloneBinary => {
            let target_exe = env::current_exe()
                .map_err(|e| format!("Failed resolving current executable path: {e}"))?;
            if !is_linux_standalone_target_writable(&target_exe) {
                return Err(format!(
                    "Executable path {} is not writable by the current user; use the terminal updater.",
                    target_exe.display()
                ));
            }
            let data_dir = resolve_xdg_data_dir();
            apply_verified_linux_standalone(staged, &target_exe, &data_dir)
        }
        _ => {
            let _ = atomic_swap_with_rollback;
            Err("In-app apply is not supported for this install method.".to_owned())
        }
    }
}

/// Prunes obsolete staged update directories and stale `.part` files under `staging_root`.
///
/// - Version directories whose parsed semver is `<= current_version` are deleted completely
///   (cleaning up already-installed Windows installers and old Linux archives after relaunch).
/// - Version directories whose parsed semver is `> current_version` are preserved so a
///   downloaded-but-unapplied update remains ready for the user; only stale `.part` files inside
///   them are removed (and the directory itself if it becomes empty).
/// - Unrelated non-semver files and directories are left untouched, except top-level `.part` files.
pub fn prune_obsolete_staged_updates(staging_root: &Path, current_version: &str) {
    if !staging_root.is_dir() {
        return;
    }
    let Some(current) = parse_semver(current_version) else {
        return;
    };
    let Ok(entries) = fs::read_dir(staging_root) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_file() {
            if path.extension().is_some_and(|e| e == "part") {
                let _ = fs::remove_file(&path);
            }
            continue;
        }
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(ver) = parse_semver(name) else {
            continue;
        };

        if ver <= current {
            let _ = fs::remove_dir_all(&path);
        } else {
            remove_part_files_in_dir(&path);
            let _ = fs::remove_dir(&path);
        }
    }
}

fn remove_part_files_in_dir(dir: &Path) {
    if let Ok(entries) = fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().is_some_and(|e| e == "part") {
                let _ = fs::remove_file(p);
            }
        }
    }
}

fn cleanup_partial_downloads(staging_root: &Path, tag: Option<&str>) {
    if let Some(tag) = tag {
        remove_part_files_in_dir(&staging_root.join(tag));
    } else if let Ok(entries) = fs::read_dir(staging_root) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                remove_part_files_in_dir(&p);
            }
        }
    }
}

/// Removes partial `.part` files, the failed staged file, and its version directory if empty.
/// Never touches the running executable or unrelated files/directories.
fn cleanup_failed_staged_update(staging_root: &Path, tag: &str, staged_path: &Path) {
    let _ = fs::remove_file(staged_path);
    cleanup_partial_downloads(staging_root, Some(tag));
    let tag_dir = staging_root.join(tag);
    if tag_dir
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| parse_semver(name).is_some())
    {
        let _ = fs::remove_dir(&tag_dir);
    }
}

/// Ensures any in-flight download task is aborted and stale `.part` files are cleaned up on drop
/// (covers both graceful channel close and `updater_handle.abort()` during app shutdown).
struct ActiveDownloadGuard {
    staging_root: PathBuf,
    active_download: Option<tokio::task::JoinHandle<()>>,
    active_download_tag: Option<String>,
}

impl ActiveDownloadGuard {
    fn new(staging_root: PathBuf) -> Self {
        Self {
            staging_root,
            active_download: None,
            active_download_tag: None,
        }
    }
}

impl Drop for ActiveDownloadGuard {
    fn drop(&mut self) {
        if let Some(prev) = self.active_download.take() {
            prev.abort();
        }
        cleanup_partial_downloads(&self.staging_root, None);
    }
}

/// Returns `true` when applying/staging a verified update for `(install_method, os)` should
/// wait for the user to click `[RESTART NOW]` rather than immediately exiting and relaunching.
fn should_defer_restart_after_apply(install_method: &InstallMethod, os: TargetOs) -> bool {
    matches!(
        (install_method, os),
        (
            InstallMethod::StandaloneBinary | InstallMethod::AppImage { .. },
            TargetOs::Linux
        ) | (InstallMethod::WindowsInstaller { .. }, TargetOs::Windows)
    )
}

/// Applies the outcome of `apply_verified_update_sync` to the updater actor state.
///
/// Returns `true` when `UpdateUiEvent::RequestAppQuit` should be emitted immediately.
/// For in-app eligible Linux and Windows Installer updates, arms `pending_relaunch` and
/// transitions directly to `InstalledPendingRestart` so active calls and unsaved messages
/// are never interrupted without clicking `[RESTART NOW]`.
fn finish_apply_outcome(
    install_method: &InstallMethod,
    os: TargetOs,
    installed_version: &str,
    outcome: Result<Option<PostExitUpdateAction>, String>,
    actor_status: &mut UpdateUiStatus,
    pending_relaunch: &mut Option<PostExitUpdateAction>,
    post_exit_slot: &PostExitActionSlot,
) -> bool {
    match outcome {
        Ok(Some(action)) => {
            if should_defer_restart_after_apply(install_method, os) {
                // On Windows Installer, arm a silent install-on-quit (without /RATRIX_RELAUNCH)
                // so exiting normally still completes the verified update without unexpectedly
                // relaunching. Clicking [RESTART NOW] upgrades the slot to relaunch=true.
                if let PostExitUpdateAction::LaunchWindowsInstaller {
                    ref installer_path,
                    ref expected_sha256,
                    scope,
                    ..
                } = action
                {
                    if let Ok(mut slot) = post_exit_slot.lock() {
                        *slot = Some(PostExitUpdateAction::LaunchWindowsInstaller {
                            installer_path: installer_path.clone(),
                            expected_sha256: expected_sha256.clone(),
                            scope,
                            relaunch: false,
                        });
                    }
                }
                *pending_relaunch = Some(action);
                actor_status.download_stage = UpdateDownloadStage::InstalledPendingRestart {
                    version: installed_version.to_owned(),
                };
                false
            } else {
                if let Ok(mut slot) = post_exit_slot.lock() {
                    *slot = Some(action);
                }
                true
            }
        }
        Ok(None) => {
            *pending_relaunch = None;
            actor_status.download_stage = UpdateDownloadStage::Idle;
            false
        }
        Err(message) => {
            *pending_relaunch = None;
            if let Ok(mut slot) = post_exit_slot.lock() {
                *slot = None;
            }
            actor_status.download_stage = UpdateDownloadStage::Failed { message };
            false
        }
    }
}

/// Immediately transitions a verified staged update through `Applying` into
/// `InstalledPendingRestart` (or `Idle` / `Failed` on error) with zero intermediate button click.
///
/// Cleans up partial/invalid staged files if apply fails. Returns `true` when the app should
/// quit immediately (unused for in-app Linux and Windows Installer paths).
#[allow(clippy::too_many_arguments)]
async fn auto_apply_verified_update<F>(
    install_method: &InstallMethod,
    os: TargetOs,
    staged: StagedVerifiedUpdate,
    staging_root: &Path,
    actor_status: &mut UpdateUiStatus,
    pending_relaunch: &mut Option<PostExitUpdateAction>,
    post_exit_slot: &PostExitActionSlot,
    evt_tx: &flume::Sender<UpdateUiEvent>,
    apply_fn: F,
) -> bool
where
    F: FnOnce(
            &InstallMethod,
            &StagedVerifiedUpdate,
        ) -> Result<Option<PostExitUpdateAction>, String>
        + Send
        + 'static,
{
    let installed_version = staged.version.clone();
    let failed_path = staged.staged_path.clone();
    actor_status.download_stage = UpdateDownloadStage::Applying;
    let _ = evt_tx
        .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
        .await;

    let method = install_method.clone();
    let res = tokio::task::spawn_blocking(move || apply_fn(&method, &staged)).await;
    let outcome = match res {
        Ok(inner) => inner,
        Err(join_err) => Err(format!("Update apply task failed: {join_err}")),
    };

    if outcome.is_err() {
        let root = staging_root.to_path_buf();
        let tag = installed_version.clone();
        let _ = tokio::task::spawn_blocking(move || {
            cleanup_failed_staged_update(&root, &tag, &failed_path);
        })
        .await;
    }

    let should_quit = finish_apply_outcome(
        install_method,
        os,
        &installed_version,
        outcome,
        actor_status,
        pending_relaunch,
        post_exit_slot,
    );
    if should_quit {
        let _ = evt_tx.send_async(UpdateUiEvent::RequestAppQuit).await;
    } else {
        let _ = evt_tx
            .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
            .await;
    }
    should_quit
}

/// Consumes `pending_relaunch` into `post_exit_slot` and returns `true` when the app should quit.
/// Safe no-op (returns `false`) if no completed install is waiting for restart.
fn trigger_pending_restart(
    pending_relaunch: &mut Option<PostExitUpdateAction>,
    post_exit_slot: &PostExitActionSlot,
) -> bool {
    let Some(mut action) = pending_relaunch.take() else {
        return false;
    };
    if let PostExitUpdateAction::LaunchWindowsInstaller {
        ref mut relaunch, ..
    } = action
    {
        *relaunch = true;
    }
    if let Ok(mut slot) = post_exit_slot.lock() {
        *slot = Some(action);
    }
    true
}

/// Starts the background update-check actor and returns the initial UI status, bridge,
/// post-exit action slot, and task handle.
pub fn start_updater_host(
    bg_runtime: &tokio::runtime::Runtime,
    store_dir: PathBuf,
    auto_check_updates: bool,
    install_method: InstallMethod,
) -> (
    UpdateUiStatus,
    UpdateUiBridge,
    PostExitActionSlot,
    tokio::task::JoinHandle<()>,
) {
    let current_version = env!("CARGO_PKG_VERSION").to_owned();
    let update_command = install_method.update_command();
    let launch_action = install_method.launch_action_for(TargetOs::current());
    let supports_in_app_download = install_method.supports_in_app_download(TargetOs::current());
    let cache_path = resolve_update_cache_path();
    let staging_root = resolve_update_staging_dir();

    let mut initial_status = UpdateUiStatus {
        current_version: current_version.clone(),
        install_method_label: install_method.label().to_owned(),
        update_command: update_command.clone(),
        auto_check_updates,
        checking: false,
        available_version: None,
        release_url: None,
        last_check_error: None,
        supports_in_app_download,
        download_stage: UpdateDownloadStage::Idle,
    };

    // Hydrate any cached available version immediately without network I/O.
    let cached = load_update_cache(&cache_path);
    hydrate_update_status_from_cache(&mut initial_status, &cached);

    let (cmd_tx, cmd_rx) = flume::bounded::<UpdateUiCommand>(16);
    let (evt_tx, evt_rx) = flume::bounded::<UpdateUiEvent>(16);
    let (dl_tx, mut dl_rx) = tokio::sync::mpsc::channel::<DownloadWorkerMsg>(32);
    let post_exit_slot: PostExitActionSlot = Arc::new(Mutex::new(None));
    let actor_post_exit_slot = Arc::clone(&post_exit_slot);

    let mut actor_status = initial_status.clone();
    let handle = bg_runtime.spawn(async move {
        // Prune obsolete staged updates (<= current_version) and stale .part files off-thread.
        let prune_root = staging_root.clone();
        let prune_ver = current_version.clone();
        let _ = tokio::task::spawn_blocking(move || {
            prune_obsolete_staged_updates(&prune_root, &prune_ver);
        })
        .await;

        let mut pending_startup_auto_check = actor_status.auto_check_updates;
        let startup_delay = tokio::time::sleep(AUTO_UPDATE_STARTUP_DELAY);
        tokio::pin!(startup_delay);
        let mut dl_guard = ActiveDownloadGuard::new(staging_root.clone());
        let mut pending_relaunch: Option<PostExitUpdateAction> = None;

        loop {
            tokio::select! {
                biased;
                Some(dl_msg) = dl_rx.recv() => {
                    match dl_msg {
                        DownloadWorkerMsg::Stage(stage) => {
                            actor_status.download_stage = stage;
                            let _ = evt_tx
                                .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                .await;
                        }
                        DownloadWorkerMsg::Ready(staged) => {
                            dl_guard.active_download = None;
                            dl_guard.active_download_tag = None;
                            let should_quit = auto_apply_verified_update(
                                &install_method,
                                TargetOs::current(),
                                staged,
                                &staging_root,
                                &mut actor_status,
                                &mut pending_relaunch,
                                &actor_post_exit_slot,
                                &evt_tx,
                                apply_verified_update_sync,
                            )
                            .await;
                            if !should_quit
                                && matches!(
                                    actor_status.download_stage,
                                    UpdateDownloadStage::InstalledPendingRestart { .. }
                                )
                            {
                                pending_startup_auto_check = false;
                            }
                        }
                        DownloadWorkerMsg::Failed(message) => {
                            dl_guard.active_download = None;
                            let failed_tag = dl_guard.active_download_tag.take();
                            let root = staging_root.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                cleanup_partial_downloads(&root, failed_tag.as_deref());
                            })
                            .await;
                            actor_status.download_stage = UpdateDownloadStage::Failed { message };
                            let _ = evt_tx
                                .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                .await;
                        }
                    }
                }
                cmd = cmd_rx.recv_async() => {
                    let Ok(cmd) = cmd else {
                        break;
                    };
                    match cmd {
                        UpdateUiCommand::CheckNow => {
                            if matches!(
                                actor_status.download_stage,
                                UpdateDownloadStage::InstalledPendingRestart { .. }
                            ) {
                                continue;
                            }
                            pending_startup_auto_check = false;
                            actor_status.checking = true;
                            actor_status.last_check_error = None;
                            let _ = evt_tx
                                .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                .await;

                            let cp = cache_path.clone();
                            let cv = current_version.clone();
                            let res =
                                tokio::task::spawn_blocking(move || check_for_updates_sync(&cp, &cv, true))
                                    .await;

                            actor_status.checking = false;
                            match res {
                                Ok(Ok((avail, url))) => {
                                    actor_status.available_version = avail;
                                    actor_status.release_url = url;
                                    actor_status.last_check_error = None;
                                }
                                Ok(Err(err)) => {
                                    actor_status.last_check_error = Some(err);
                                }
                                Err(join_err) => {
                                    actor_status.last_check_error =
                                        Some(format!("Update check task error: {join_err}"));
                                }
                            }
                            let _ = evt_tx
                                .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                .await;
                        }
                        UpdateUiCommand::SetAutoCheck(enabled) => {
                            actor_status.auto_check_updates = enabled;
                            if !enabled {
                                pending_startup_auto_check = false;
                            }
                            let sd = store_dir.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                let mut prefs = load_rtc_prefs(&sd);
                                prefs.auto_check_updates = enabled;
                                if let Err(err) = save_rtc_prefs(&sd, &prefs) {
                                    tracing::warn!(%err, "Failed saving auto_check_updates preference");
                                }
                            })
                            .await;
                            let _ = evt_tx
                                .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                .await;
                        }
                        UpdateUiCommand::LaunchTerminalUpdate => {
                            let action = launch_action.clone();
                            let cur_ver = actor_status.current_version.clone();
                            let tgt_ver = actor_status.available_version.clone();
                            let pkg_fmt = actor_status.install_method_label.clone();
                            let launched = tokio::task::spawn_blocking(move || {
                                launch_update(&action, &cur_ver, tgt_ver.as_deref(), &pkg_fmt)
                            })
                            .await
                            .unwrap_or(false);
                            let _ = evt_tx
                                .send_async(UpdateUiEvent::TerminalLaunchResult {
                                    launched,
                                    command: actor_status.update_command.clone(),
                                })
                                .await;
                        }
                        UpdateUiCommand::StartInAppDownload => {
                            if matches!(
                                actor_status.download_stage,
                                UpdateDownloadStage::InstalledPendingRestart { .. }
                            ) {
                                continue;
                            }
                            if let Some(prev) = dl_guard.active_download.take() {
                                prev.abort();
                                let _ = prev.await;
                            }
                            dl_guard.active_download_tag = None;
                            let root_cleanup = staging_root.clone();
                            let _ = tokio::task::spawn_blocking(move || {
                                cleanup_partial_downloads(&root_cleanup, None);
                            })
                            .await;

                            if !supports_in_app_download {
                                actor_status.download_stage = UpdateDownloadStage::Failed {
                                    message: "In-app download is not supported for this install method."
                                        .to_owned(),
                                };
                                let _ = evt_tx
                                    .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                    .await;
                                continue;
                            }

                            let Some(tag) = actor_status.available_version.clone() else {
                                actor_status.download_stage = UpdateDownloadStage::Failed {
                                    message: "No newer release is currently available.".to_owned(),
                                };
                                let _ = evt_tx
                                    .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                    .await;
                                continue;
                            };
                            let Some(asset_name) =
                                install_method.release_asset_name_for(&tag, TargetOs::current())
                            else {
                                actor_status.download_stage = UpdateDownloadStage::Failed {
                                    message: format!(
                                        "No release asset matches {} ({tag}).",
                                        install_method.label()
                                    ),
                                };
                                let _ = evt_tx
                                    .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                    .await;
                                continue;
                            };

                            let verifying_key = match configured_verifying_key() {
                                Ok(k) => k,
                                Err(err) => {
                                    actor_status.download_stage = UpdateDownloadStage::Failed {
                                        message: err.to_string(),
                                    };
                                    let _ = evt_tx
                                        .send_async(UpdateUiEvent::StatusUpdated(Box::new(
                                            actor_status.clone(),
                                        )))
                                        .await;
                                    continue;
                                }
                            };

                            dl_guard.active_download_tag = Some(tag.clone());
                            actor_status.download_stage = UpdateDownloadStage::FetchingManifest;
                            let _ = evt_tx
                                .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                .await;

                            let cv = current_version.clone();
                            let root = staging_root.clone();
                            let worker_tx = dl_tx.clone();
                            dl_guard.active_download = Some(tokio::spawn(run_signed_download_worker(
                                cv,
                                tag,
                                asset_name,
                                root,
                                verifying_key,
                                worker_tx,
                            )));
                        }
                        UpdateUiCommand::CancelInAppDownload => {
                            if let Some(prev) = dl_guard.active_download.take() {
                                prev.abort();
                                let _ = prev.await;
                            }
                            let root = staging_root.clone();
                            let tag = dl_guard.active_download_tag.take();
                            let _ = tokio::task::spawn_blocking(move || {
                                cleanup_partial_downloads(&root, tag.as_deref());
                            })
                            .await;
                            actor_status.download_stage = UpdateDownloadStage::Idle;
                            let _ = evt_tx
                                .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                                .await;
                        }
                        UpdateUiCommand::RestartNow => {
                            if trigger_pending_restart(
                                &mut pending_relaunch,
                                &actor_post_exit_slot,
                            ) {
                                let _ = evt_tx.send_async(UpdateUiEvent::RequestAppQuit).await;
                            }
                        }
                        UpdateUiCommand::MarkWhatsNewSeen { version } => {
                            let clean = version.trim().trim_start_matches(['v', 'V']).to_owned();
                            if !clean.is_empty() {
                                let sd = store_dir.clone();
                                let _ = tokio::task::spawn_blocking(move || {
                                    let mut prefs = load_rtc_prefs(&sd);
                                    if prefs.last_seen_whats_new_version.as_deref()
                                        != Some(clean.as_str())
                                    {
                                        prefs.last_seen_whats_new_version = Some(clean);
                                        if let Err(err) = save_rtc_prefs(&sd, &prefs) {
                                            tracing::warn!(%err, "Failed saving last_seen_whats_new_version preference");
                                        }
                                    }
                                })
                                .await;
                            }
                        }
                    }
                }
                () = &mut startup_delay, if pending_startup_auto_check => {
                    pending_startup_auto_check = false;
                    let cp = cache_path.clone();
                    let cv = current_version.clone();
                    if let Ok(Ok((avail, url))) =
                        tokio::task::spawn_blocking(move || check_for_updates_sync(&cp, &cv, false)).await
                    {
                        actor_status.available_version = avail;
                        actor_status.release_url = url;
                        let _ = evt_tx
                            .send_async(UpdateUiEvent::StatusUpdated(Box::new(actor_status.clone())))
                            .await;
                    }
                }
            }
        }
        drop(dl_guard);
    });

    (
        initial_status,
        UpdateUiBridge { cmd_tx, evt_rx },
        post_exit_slot,
        handle,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn semver_comparison_accepts_upgrades_and_rejects_same_downgrade_or_prerelease() {
        assert_eq!(
            is_newer_version("v0.3.1", "0.3.0"),
            Some("v0.3.1".to_owned())
        );
        assert_eq!(
            is_newer_version("0.4.0", "0.3.1"),
            Some("v0.4.0".to_owned())
        );
        assert_eq!(is_newer_version("v0.3.0", "0.3.0"), None);
        assert_eq!(is_newer_version("0.3.0", "0.3.1"), None);
        assert_eq!(is_newer_version("v0.3.2-rc.1", "0.3.0"), None);
        assert_eq!(is_newer_version("draft-tag", "0.3.0"), None);
    }

    #[test]
    fn detect_install_method_identifies_git_flatpak_nix_and_standalone() {
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir_all(dir.path().join(".git")).expect("create .git");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"ratrix\"\n",
        )
        .expect("write Cargo.toml");
        let nested_exe = dir.path().join("target/release/ratrix");
        fs::create_dir_all(nested_exe.parent().expect("parent")).expect("create target/release");
        fs::write(&nested_exe, b"").expect("write exe");

        assert_eq!(
            detect_install_method_with(Some(&nested_exe), None, None, |_| None),
            InstallMethod::GitSource {
                repo_dir: dir.path().to_path_buf(),
            }
        );

        let usr_exe = Path::new("/usr/bin/ratrix");
        assert_eq!(
            detect_install_method_with(
                Some(usr_exe),
                None,
                Some("io.github.m_k_b_solutions.Ratrix"),
                |_| None
            ),
            InstallMethod::Flatpak
        );

        let nix_exe = Path::new("/nix/store/abc123-ratrix-0.3.1/bin/ratrix");
        assert_eq!(
            detect_install_method_with(Some(nix_exe), None, None, |_| None),
            InstallMethod::Nix
        );

        let local_exe = Path::new("/home/user/.local/bin/ratrix");
        assert_eq!(
            detect_install_method_with(Some(local_exe), None, None, |_| None),
            InstallMethod::StandaloneBinary
        );
    }

    #[test]
    fn package_manager_probe_skipped_for_non_system_install_paths() {
        use std::cell::Cell;

        let calls = Cell::new(0_u32);
        let probe = |_: &Path| {
            calls.set(calls.get() + 1);
            Some(InstallMethod::Apt)
        };

        for local_exe in [
            Path::new("/home/user/project/target/release/ratrix"),
            Path::new("/tmp/ratrix-dev/target/debug/ratrix"),
            Path::new("/home/user/.local/bin/ratrix"),
            Path::new("/usr/share/ratrix/ratrix"),
            Path::new("/srv/ratrix/ratrix"),
        ] {
            assert_eq!(
                detect_install_method_with(Some(local_exe), None, None, probe),
                InstallMethod::StandaloneBinary,
                "{local_exe:?} must not probe package managers"
            );
        }
        assert_eq!(calls.get(), 0);

        for system_exe in [
            Path::new("/usr/bin/ratrix"),
            Path::new("/usr/local/bin/ratrix"),
            Path::new("/opt/ratrix/bin/ratrix"),
        ] {
            assert_eq!(
                detect_install_method_with(Some(system_exe), None, None, probe),
                InstallMethod::Apt,
                "{system_exe:?} should probe package managers"
            );
        }
        assert_eq!(calls.get(), 3);
    }

    #[test]
    fn command_builder_covers_all_seven_variants_and_never_auto_executes() {
        let git = InstallMethod::GitSource {
            repo_dir: PathBuf::from("/tmp/my 'repo'/ratrix"),
        };
        assert_eq!(
            git.update_command_for(TargetOs::Linux),
            "cd '/tmp/my '\\''repo'\\''/ratrix' && git fetch --tags && git pull --ff-only && cargo build --release --locked"
        );
        assert_eq!(
            InstallMethod::Apt.update_command(),
            "sudo apt update && sudo apt install --only-upgrade ratrix"
        );
        assert_eq!(
            InstallMethod::Dnf.update_command(),
            "sudo dnf upgrade ratrix"
        );
        assert_eq!(
            InstallMethod::PacmanAur.update_command(),
            "yay -Syu ratrix-bin"
        );
        assert_eq!(
            flatpak_update_command(None),
            "flatpak update io.github.m_k_b_solutions.Ratrix"
        );
        assert_eq!(
            flatpak_update_command(Some("   ")),
            "flatpak update io.github.m_k_b_solutions.Ratrix"
        );
        assert_eq!(
            flatpak_update_command(Some("org.example.CustomRatrix")),
            "flatpak update org.example.CustomRatrix"
        );
        if env::var_os("FLATPAK_ID")
            .as_deref()
            .and_then(|v| v.to_str())
            .map(str::trim)
            .is_none_or(str::is_empty)
        {
            assert_eq!(
                InstallMethod::Flatpak.update_command(),
                "flatpak update io.github.m_k_b_solutions.Ratrix"
            );
        }
        assert_eq!(
            InstallMethod::Nix.update_command(),
            "nix profile upgrade ratrix"
        );
        assert_eq!(
            InstallMethod::StandaloneBinary.update_command_for(TargetOs::Linux),
            "curl -fsSL https://raw.githubusercontent.com/M-K-B-Solutions/Ratrix/main/assets/linux/install.sh | bash"
        );

        let script = build_interactive_update_shell_script(&InstallMethod::Apt.update_command());
        let read_pos = script.find("read -r").expect("must prompt before running");
        let eval_pos = script
            .find("eval \"$RATRIX_CMD\"")
            .expect("must eval after prompt");
        assert!(read_pos < eval_pos);
        assert!(script.contains("Press [Enter] to run it now, or [Ctrl+C] to cancel"));

        assert_eq!(
            terminal_launch_args("kitty", "echo hi"),
            vec!["--", "sh", "-c", "echo hi"]
        );
        assert_eq!(
            terminal_launch_args("konsole", "echo hi"),
            vec!["-e", "sh", "-c", "echo hi"]
        );
        assert_eq!(
            terminal_launch_args("wezterm", "echo hi"),
            vec!["start", "--", "sh", "-c", "echo hi"]
        );
    }

    #[test]
    fn windows_standalone_update_command_never_runs_the_linux_installer() {
        let cmd = InstallMethod::StandaloneBinary.update_command_for(TargetOs::Windows);
        assert!(!cmd.contains("install.sh"), "{cmd}");
        assert!(!cmd.contains("| bash"), "{cmd}");
        assert_eq!(
            cmd,
            "https://github.com/M-K-B-Solutions/Ratrix/releases/latest"
        );
    }

    #[test]
    fn windows_standalone_update_opens_the_release_page_instead_of_a_terminal() {
        assert_eq!(
            InstallMethod::StandaloneBinary.launch_action_for(TargetOs::Windows),
            UpdateLaunch::OpenUrl("https://github.com/M-K-B-Solutions/Ratrix/releases/latest")
        );
    }

    #[test]
    fn linux_update_actions_stay_terminal_commands() {
        let cases = [
            (
                InstallMethod::StandaloneBinary,
                "curl -fsSL https://raw.githubusercontent.com/M-K-B-Solutions/Ratrix/main/assets/linux/install.sh | bash",
            ),
            (
                InstallMethod::Apt,
                "sudo apt update && sudo apt install --only-upgrade ratrix",
            ),
            (InstallMethod::Dnf, "sudo dnf upgrade ratrix"),
            (InstallMethod::PacmanAur, "yay -Syu ratrix-bin"),
        ];
        for (method, expected) in cases {
            assert_eq!(method.update_command_for(TargetOs::Linux), expected);
            assert_eq!(
                method.launch_action_for(TargetOs::Linux),
                UpdateLaunch::Terminal(expected.to_owned())
            );
        }
    }

    #[test]
    fn git_source_path_quoting_matches_the_target_shell() {
        let windows = InstallMethod::GitSource {
            repo_dir: PathBuf::from(r"D:\My Code & Tools\ratrix"),
        }
        .update_command_for(TargetOs::Windows);
        assert_eq!(
            windows,
            r#"cd /d "D:\My Code & Tools\ratrix" && git fetch --tags && git pull --ff-only && cargo build --release --locked"#
        );
        assert!(!windows.contains('\''));

        let linux = InstallMethod::GitSource {
            repo_dir: PathBuf::from("/home/user/My Code & Tools/ratrix"),
        }
        .update_command_for(TargetOs::Linux);
        assert_eq!(
            linux,
            "cd '/home/user/My Code & Tools/ratrix' && git fetch --tags && git pull --ff-only && cargo build --release --locked"
        );
    }

    #[test]
    fn windows_confirmation_displays_git_source_command_without_parsing_it() {
        let cmd = InstallMethod::GitSource {
            repo_dir: PathBuf::from(r"C:\src\ratrix"),
        }
        .update_command_for(TargetOs::Windows);
        assert!(cmd.contains(" && git pull --ff-only && cargo build"));

        let launch = windows_terminal_launch(&cmd);
        let line = launch.args.join(" ");
        let (before_pause, _) = line.split_once(" pause ").expect("must pause");

        // Anything from the command that reaches cmd.exe's parser here can run unconfirmed.
        for fragment in ["&&", "git fetch", "git pull", "cargo build"] {
            assert!(
                !before_pause.contains(fragment),
                "`{fragment}` reaches cmd.exe before the pause: {before_pause}"
            );
        }
        // Delayed expansion substitutes the value only after operators have been parsed.
        assert!(launch.args.contains(&"/V:ON".to_owned()));
        assert!(before_pause.contains("echo   !RATRIX_UPDATE_CMD!"));
        assert_eq!(launch.envs, vec![(WINDOWS_UPDATE_CMD_ENV, cmd)]);

        // The command line is constant: no command text can alter it.
        for hostile in [
            "a && b",
            "a | b",
            "a & b",
            "a > b",
            "a < b",
            "a ^& b",
            "a \" & b",
            "a %PATH% & b",
        ] {
            let other = windows_terminal_launch(hostile);
            assert_eq!(other.args, launch.args, "{hostile}");
            assert_eq!(
                other.envs,
                vec![(WINDOWS_UPDATE_CMD_ENV, hostile.to_owned())]
            );
        }
    }

    // `Command` does not expose its creation flags and the flash is only visible on a real
    // Windows desktop, so this pins the call sites to the helper that sets the flag.
    #[test]
    fn background_update_subprocesses_suppress_the_console_window() {
        let src = include_str!("updater.rs");
        let prod = &src[..src.find("mod tests {").expect("test module marker")];
        for program in ["curl", "cmd.exe"] {
            assert!(
                prod.contains(&format!("background_command(\"{program}\")")),
                "{program} must be spawned through background_command"
            );
            assert!(
                !prod.contains(&format!("Command::new(\"{program}\")")),
                "{program} must not be spawned with a bare Command::new"
            );
        }
        assert!(prod.contains("const CREATE_NO_WINDOW: u32 = 0x0800_0000;"));
        assert!(prod.contains("cmd.creation_flags(CREATE_NO_WINDOW);"));
    }

    // P01 T1-2: Ratrix may pin `__EGL_VENDOR_LIBRARY_FILENAMES` for its own process; browsers,
    // terminals and helpers it launches must see the user's original environment instead.
    #[test]
    fn child_processes_scrub_ratrix_injected_startup_env() {
        // Normalize CRLF so the source-text assertions hold on Windows checkouts too.
        let src = include_str!("updater.rs").replace("\r\n", "\n");
        let prod = &src[..src.find("mod tests {").expect("test module marker")];
        for spawn_site in [
            "let mut cmd = Command::new(program);\n    ratrix::startup_env::scrub_injected_env(&mut cmd);",
            "scrub_injected_env(&mut Command::new(&exe))",
            "scrub_injected_env(&mut Command::new(opener))",
            "scrub_injected_env(&mut Command::new(\"dpkg\"))",
            "scrub_injected_env(&mut Command::new(\"rpm\"))",
            "scrub_injected_env(&mut Command::new(\"pacman\"))",
        ] {
            assert!(prod.contains(spawn_site), "missing env scrub at: {spawn_site}");
        }
    }

    #[test]
    fn etag_and_24h_cache_throttle_skips_redundant_checks() {
        let cache = UpdateCheckCache {
            etag: Some("\"abc123\"".to_owned()),
            last_checked_epoch: 1_700_000_000,
            latest_tag: Some("v0.3.1".to_owned()),
            release_url: Some(
                "https://github.com/M-K-B-Solutions/Ratrix/releases/tag/v0.3.1".to_owned(),
            ),
        };

        // Within 24h window -> skip network unless forced.
        assert!(should_skip_network_check(
            &cache,
            1_700_000_000 + UPDATE_CHECK_INTERVAL_SECS - 1,
            false
        ));
        assert!(!should_skip_network_check(
            &cache,
            1_700_000_000 + UPDATE_CHECK_INTERVAL_SECS - 1,
            true
        ));
        // Past 24h window -> do not skip.
        assert!(!should_skip_network_check(
            &cache,
            1_700_000_000 + UPDATE_CHECK_INTERVAL_SECS,
            false
        ));

        // 304 Not Modified preserves cached tag and advances timestamp.
        let after_304 = parse_github_release_response(
            304,
            "HTTP/2 304\r\netag: \"def456\"\r\n",
            "",
            &cache,
            1_700_090_000,
        )
        .expect("304 parse");
        assert_eq!(after_304.latest_tag.as_deref(), Some("v0.3.1"));
        assert_eq!(after_304.etag.as_deref(), Some("\"def456\""));
        assert_eq!(after_304.last_checked_epoch, 1_700_090_000);
    }

    #[test]
    fn cache_hydration_rejects_same_or_older_tag_and_clears_stale_release_url() {
        let dir = TempDir::new().expect("tempdir");
        let cache_path = dir.path().join("update_check.json");

        for same_tag in ["v0.3.2", "0.3.2", "v0.3.1"] {
            let cache = UpdateCheckCache {
                etag: Some("\"etag-032\"".to_owned()),
                last_checked_epoch: current_epoch_secs(),
                latest_tag: Some(same_tag.to_owned()),
                release_url: Some(
                    "https://github.com/M-K-B-Solutions/Ratrix/releases/tag/v0.3.2".to_owned(),
                ),
            };
            save_update_cache(&cache_path, &cache);
            let loaded = load_update_cache(&cache_path);

            let mut status = UpdateUiStatus {
                current_version: "0.3.2".to_owned(),
                available_version: Some("v0.3.2".to_owned()),
                release_url: Some("https://stale.example/release".to_owned()),
                ..Default::default()
            };
            hydrate_update_status_from_cache(&mut status, &loaded);
            assert_eq!(status.available_version, None, "tag={same_tag}");
            assert_eq!(status.release_url, None, "tag={same_tag}");

            let (avail, url) =
                check_for_updates_sync(&cache_path, "0.3.2", false).expect("cached check");
            assert_eq!(avail, None, "tag={same_tag}");
            assert_eq!(url, None, "tag={same_tag}");
        }

        // Strictly newer tag still hydrates both available_version and release_url.
        let newer_cache = UpdateCheckCache {
            etag: None,
            last_checked_epoch: current_epoch_secs(),
            latest_tag: Some("v0.3.3".to_owned()),
            release_url: Some(
                "https://github.com/M-K-B-Solutions/Ratrix/releases/tag/v0.3.3".to_owned(),
            ),
        };
        let mut status = UpdateUiStatus {
            current_version: "0.3.2".to_owned(),
            ..Default::default()
        };
        hydrate_update_status_from_cache(&mut status, &newer_cache);
        assert_eq!(status.available_version.as_deref(), Some("v0.3.3"));
        assert_eq!(
            status.release_url.as_deref(),
            Some("https://github.com/M-K-B-Solutions/Ratrix/releases/tag/v0.3.3")
        );
    }

    #[test]
    fn update_terminal_scripts_render_header_stages_and_preserve_safety() {
        let cmd = InstallMethod::StandaloneBinary.update_command_for(TargetOs::Linux);
        let sh = build_interactive_update_shell_script_with_meta(
            &cmd,
            "v0.4.1",
            Some("v0.4.2"),
            "Standalone Binary",
        );
        for required in [
            "RATRIX UPDATER",
            "v0.4.1 -> v0.4.2",
            "Standalone Binary",
            "NO_COLOR",
            "[1/4] Preparing",
            "[2/4] Downloading / Verifying",
            "[3/4] Installing",
            "[4/4] Done",
            "Press [Enter] to run it now, or [Ctrl+C] to cancel",
            "[OK]",
            "[ERR]",
            "install.sh | bash",
        ] {
            assert!(sh.contains(required), "missing `{required}` in:\n{sh}");
        }
        let read_pos = sh.find("read -r").expect("must prompt before eval");
        let eval_pos = sh.find("eval \"$RATRIX_CMD\"").expect("must eval command");
        assert!(read_pos < eval_pos);

        let win = windows_terminal_launch_with_meta(
            "git pull && cargo build --release --locked",
            Some("0.4.1"),
            Some("v0.4.2"),
            Some("Git Source"),
        );
        let win_line = win.args.join(" ");
        for required in [
            "RATRIX UPDATER",
            "0.4.1 - v0.4.2",
            "Git Source",
            "[1/3] Preparing",
            "!RATRIX_UPDATE_CMD!",
            "[2/3] Running update...",
            "[3/3] Done",
            "ERRORLEVEL",
        ] {
            assert!(
                win_line.contains(required),
                "missing `{required}` in:\n{win_line}"
            );
        }
        assert!(win_line.is_ascii(), "Windows prompt must stay ASCII-safe");
        let clean = sanitize_windows_meta("v0.4.2 & calc | %PATH% ^ \"bad\"");
        assert!(!clean.contains('&') && !clean.contains('|') && !clean.contains('%'));
    }

    #[test]
    fn detect_windows_installer_matches_registry_and_sibling_without_false_portable_hits() {
        let pf = [r"C:\Program Files", r"C:\Program Files (x86)"];

        // HKCU match handles trailing backslash, casing differences, and verbatim \\?\ prefix.
        let per_user_exe = Path::new(r"\\?\C:\Users\Alex\AppData\Local\Programs\Ratrix\ratrix.exe");
        assert_eq!(
            detect_windows_installer_with(
                Some(per_user_exe),
                Some(r"c:\users\alex\appdata\local\programs\ratrix\"),
                None,
                false,
                &pf,
            ),
            Some(WindowsInstallScope::PerUser)
        );

        // HKLM match resolves to AllUsers.
        let all_users_exe = Path::new(r"C:\Program Files\Ratrix\ratrix.exe");
        assert_eq!(
            detect_windows_installer_with(
                Some(all_users_exe),
                None,
                Some(r"C:\Program Files\Ratrix\"),
                false,
                &pf,
            ),
            Some(WindowsInstallScope::AllUsers)
        );

        // Portable copy elsewhere must NOT match an existing HKCU or HKLM install.
        let portable_exe = Path::new(r"D:\Portable\Ratrix\ratrix.exe");
        assert_eq!(
            detect_windows_installer_with(
                Some(portable_exe),
                Some(r"C:\Users\Alex\AppData\Local\Programs\Ratrix\"),
                Some(r"C:\Program Files\Ratrix\"),
                false,
                &pf,
            ),
            None
        );

        // Sibling unins000.exe fallback infers scope from Program Files prefix.
        assert_eq!(
            detect_windows_installer_with(Some(all_users_exe), None, None, true, &pf),
            Some(WindowsInstallScope::AllUsers)
        );
        assert_eq!(
            detect_windows_installer_with(
                Some(Path::new(r"C:\Users\Alex\Custom\Ratrix\ratrix.exe")),
                None,
                None,
                true,
                &pf,
            ),
            Some(WindowsInstallScope::PerUser)
        );
    }

    #[test]
    fn detect_install_method_for_os_covers_windows_and_appimage_precedence() {
        let dir = TempDir::new().expect("tempdir");
        fs::create_dir_all(dir.path().join(".git")).expect("create .git");
        fs::write(
            dir.path().join("Cargo.toml"),
            "[package]\nname = \"ratrix\"\n",
        )
        .expect("write Cargo.toml");
        let repo_exe = dir.path().join("target/release/ratrix.exe");
        fs::create_dir_all(repo_exe.parent().expect("parent")).expect("create dir");
        fs::write(&repo_exe, b"").expect("write exe");

        // GitSource wins on Windows too.
        assert_eq!(
            detect_install_method_for_os(
                TargetOs::Windows,
                Some(&repo_exe),
                None,
                None,
                None,
                |_| Some(InstallMethod::Apt),
                |_| Some(WindowsInstallScope::PerUser),
            ),
            InstallMethod::GitSource {
                repo_dir: dir.path().to_path_buf(),
            }
        );

        // Windows installer vs portable.
        let win_exe = Path::new(r"C:\Users\Alex\AppData\Local\Programs\Ratrix\ratrix.exe");
        assert_eq!(
            detect_install_method_for_os(
                TargetOs::Windows,
                Some(win_exe),
                None,
                None,
                None,
                |_| None,
                |_| Some(WindowsInstallScope::PerUser),
            ),
            InstallMethod::WindowsInstaller {
                scope: WindowsInstallScope::PerUser,
            }
        );
        assert_eq!(
            detect_install_method_for_os(
                TargetOs::Windows,
                Some(win_exe),
                None,
                None,
                None,
                |_| None,
                |_| Some(WindowsInstallScope::AllUsers),
            ),
            InstallMethod::WindowsInstaller {
                scope: WindowsInstallScope::AllUsers,
            }
        );
        assert_eq!(
            detect_install_method_for_os(
                TargetOs::Windows,
                Some(win_exe),
                None,
                None,
                None,
                |_| None,
                |_| None,
            ),
            InstallMethod::WindowsPortable
        );

        // Linux AppImage detection + Flatpak precedence.
        let mount_exe = Path::new("/tmp/.mount_Ratrix123/usr/bin/ratrix");
        let appimage_file = Path::new("/home/user/Applications/Ratrix-v0.4.6-x86_64.AppImage");
        assert_eq!(
            detect_install_method_for_os(
                TargetOs::Linux,
                Some(mount_exe),
                None,
                None,
                Some(appimage_file),
                |_| Some(InstallMethod::Apt),
                |_| Some(WindowsInstallScope::PerUser),
            ),
            InstallMethod::AppImage {
                path: appimage_file.to_path_buf(),
            }
        );
        assert_eq!(
            detect_install_method_for_os(
                TargetOs::Linux,
                Some(mount_exe),
                None,
                Some("io.github.m_k_b_solutions.Ratrix"),
                Some(appimage_file),
                |_| None,
                |_| None,
            ),
            InstallMethod::Flatpak
        );
    }

    #[test]
    fn release_asset_names_aumid_flag_and_actions_match_install_method() {
        let per_user = InstallMethod::WindowsInstaller {
            scope: WindowsInstallScope::PerUser,
        };
        let all_users = InstallMethod::WindowsInstaller {
            scope: WindowsInstallScope::AllUsers,
        };
        let portable = InstallMethod::WindowsPortable;
        let appimage = InstallMethod::AppImage {
            path: PathBuf::from("/home/user/Ratrix.AppImage"),
        };

        assert!(per_user.uses_registered_windows_aumid());
        assert!(all_users.uses_registered_windows_aumid());
        for method in [
            &portable,
            &appimage,
            &InstallMethod::StandaloneBinary,
            &InstallMethod::Flatpak,
            &InstallMethod::Apt,
            &InstallMethod::GitSource {
                repo_dir: PathBuf::from("/tmp/repo"),
            },
        ] {
            assert!(!method.uses_registered_windows_aumid(), "{method:?}");
        }

        assert_eq!(
            per_user.release_asset_name_for("v0.4.7", TargetOs::Windows),
            Some("ratrix-v0.4.7-x86_64-windows-setup.exe".to_owned())
        );
        assert_eq!(
            all_users.release_asset_name_for("0.4.7", TargetOs::Windows),
            Some("ratrix-v0.4.7-x86_64-windows-setup.exe".to_owned())
        );
        assert_eq!(
            portable.release_asset_name_for("v0.4.7", TargetOs::Windows),
            Some("ratrix-v0.4.7-x86_64-pc-windows-msvc.zip".to_owned())
        );
        assert_eq!(
            InstallMethod::StandaloneBinary.release_asset_name_for("v0.4.7", TargetOs::Windows),
            Some("ratrix-v0.4.7-x86_64-pc-windows-msvc.zip".to_owned())
        );
        assert_eq!(
            appimage.release_asset_name_for("v0.4.7", TargetOs::Linux),
            Some("Ratrix-v0.4.7-x86_64.AppImage".to_owned())
        );
        assert_eq!(
            InstallMethod::StandaloneBinary.release_asset_name_for("0.4.7", TargetOs::Linux),
            Some("ratrix-v0.4.7-x86_64-linux.tar.gz".to_owned())
        );

        // Reject invalid/prerelease tags and package-manager/source methods.
        assert_eq!(
            per_user.release_asset_name_for("v0.4.7-rc.1", TargetOs::Windows),
            None
        );
        assert_eq!(
            InstallMethod::Apt.release_asset_name_for("v0.4.7", TargetOs::Linux),
            None
        );

        // Windows installer, portable, and AppImage never invoke install.sh.
        for (method, os) in [
            (&per_user, TargetOs::Windows),
            (&all_users, TargetOs::Windows),
            (&portable, TargetOs::Windows),
            (&appimage, TargetOs::Linux),
        ] {
            let cmd = method.update_command_for(os);
            assert!(!cmd.contains("install.sh"), "{method:?}: {cmd}");
            assert!(!cmd.contains("| bash"), "{method:?}: {cmd}");
            assert_eq!(
                method.launch_action_for(os),
                UpdateLaunch::OpenUrl(GITHUB_LATEST_RELEASE_PAGE_URL)
            );
        }
        assert_eq!(per_user.label(), "Windows Installer");
        assert_eq!(all_users.label(), "Windows Installer (All Users)");
        assert_eq!(portable.label(), "Windows Portable");
        assert_eq!(appimage.label(), "AppImage");
    }

    #[test]
    fn in_app_download_eligibility_labels_urls_and_silent_args() {
        let per_user = InstallMethod::WindowsInstaller {
            scope: WindowsInstallScope::PerUser,
        };
        let all_users = InstallMethod::WindowsInstaller {
            scope: WindowsInstallScope::AllUsers,
        };
        let portable = InstallMethod::WindowsPortable;
        let appimage = InstallMethod::AppImage {
            path: PathBuf::from("/home/user/Ratrix.AppImage"),
        };

        assert!(per_user.supports_in_app_download(TargetOs::Windows));
        assert!(all_users.supports_in_app_download(TargetOs::Windows));
        assert!(portable.supports_in_app_download(TargetOs::Windows));
        assert!(appimage.supports_in_app_download(TargetOs::Linux));

        for (method, os) in [
            (InstallMethod::Apt, TargetOs::Linux),
            (InstallMethod::Dnf, TargetOs::Linux),
            (InstallMethod::PacmanAur, TargetOs::Linux),
            (InstallMethod::Flatpak, TargetOs::Linux),
            (InstallMethod::Nix, TargetOs::Linux),
            (
                InstallMethod::GitSource {
                    repo_dir: PathBuf::from("/tmp/repo"),
                },
                TargetOs::Windows,
            ),
        ] {
            assert!(!method.supports_in_app_download(os), "{method:?}");
        }

        // Linux StandaloneBinary eligibility follows target parent directory writability.
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::PermissionsExt;

            let writable_dir = TempDir::new().expect("tempdir");
            let writable_exe = writable_dir.path().join("ratrix");
            fs::write(&writable_exe, b"old").expect("write");
            assert!(InstallMethod::StandaloneBinary
                .supports_in_app_download_at(TargetOs::Linux, Some(&writable_exe)));

            let ro_dir = TempDir::new().expect("tempdir");
            let ro_sub = ro_dir.path().join("bin");
            fs::create_dir_all(&ro_sub).expect("mkdir");
            let ro_exe = ro_sub.join("ratrix");
            fs::write(&ro_exe, b"old").expect("write");
            let mut perms = fs::metadata(&ro_sub).expect("meta").permissions();
            perms.set_mode(0o555);
            fs::set_permissions(&ro_sub, perms).expect("chmod 0555");
            // Only assert non-writable when not running as root (uid 0 bypasses DAC mode bits).
            let ro_writable_probe = tempfile::Builder::new().tempfile_in(&ro_sub).is_ok();
            assert_eq!(
                InstallMethod::StandaloneBinary
                    .supports_in_app_download_at(TargetOs::Linux, Some(&ro_exe)),
                ro_writable_probe
            );
            let mut restore = fs::metadata(&ro_sub).expect("meta").permissions();
            restore.set_mode(0o755);
            fs::set_permissions(&ro_sub, restore).expect("chmod 0755");

            assert!(
                !InstallMethod::StandaloneBinary.supports_in_app_download_at(
                    TargetOs::Linux,
                    Some(Path::new("/nonexistent/ratrix-dir/ratrix"))
                )
            );
            assert!(
                !InstallMethod::StandaloneBinary.supports_in_app_download_at(TargetOs::Linux, None)
            );
        }

        assert_eq!(
            windows_installer_silent_args_with_relaunch(WindowsInstallScope::PerUser, true),
            vec![
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/CURRENTUSER",
                "/RATRIX_RELAUNCH"
            ]
        );
        assert_eq!(
            windows_installer_silent_args_with_relaunch(WindowsInstallScope::AllUsers, true),
            vec![
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/ALLUSERS",
                "/RATRIX_RELAUNCH"
            ]
        );
        assert_eq!(
            windows_installer_silent_args_with_relaunch(WindowsInstallScope::PerUser, false),
            vec![
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/CURRENTUSER",
            ]
        );
        assert_eq!(
            windows_installer_silent_args_with_relaunch(WindowsInstallScope::AllUsers, false),
            vec![
                "/VERYSILENT",
                "/SUPPRESSMSGBOXES",
                "/NORESTART",
                "/ALLUSERS",
            ]
        );
        assert_eq!(
            release_download_url("v0.4.7", "SHA256SUMS.txt.sig"),
            "https://github.com/M-K-B-Solutions/Ratrix/releases/download/v0.4.7/SHA256SUMS.txt.sig"
        );
    }

    #[test]
    fn cleanup_partial_downloads_sweeps_single_tag_and_all_tags_without_touching_finalized() {
        let dir = TempDir::new().expect("tempdir");
        let v1_dir = dir.path().join("v0.4.7");
        let v2_dir = dir.path().join("v0.4.8");
        fs::create_dir_all(&v1_dir).expect("mkdir v1");
        fs::create_dir_all(&v2_dir).expect("mkdir v2");

        let v1_part = v1_dir.join("ratrix.AppImage.part");
        let v1_final = v1_dir.join("ratrix.AppImage");
        let v2_part = v2_dir.join("ratrix.AppImage.part");
        let v2_final = v2_dir.join("ratrix.AppImage");
        fs::write(&v1_part, b"partial-1").expect("write");
        fs::write(&v1_final, b"final-1").expect("write");
        fs::write(&v2_part, b"partial-2").expect("write");
        fs::write(&v2_final, b"final-2").expect("write");

        cleanup_partial_downloads(dir.path(), Some("v0.4.7"));
        assert!(!v1_part.exists());
        assert!(v1_final.exists());
        assert!(v2_part.exists());

        cleanup_partial_downloads(dir.path(), None);
        assert!(!v2_part.exists());
        assert!(v1_final.exists());
        assert!(v2_final.exists());

        // ActiveDownloadGuard sweeps stale .part files on drop (covers actor shutdown/abort).
        let v3_dir = dir.path().join("v0.4.9");
        fs::create_dir_all(&v3_dir).expect("mkdir v3");
        let v3_part = v3_dir.join("setup.exe.part");
        fs::write(&v3_part, b"partial-3").expect("write");
        drop(ActiveDownloadGuard::new(dir.path().to_path_buf()));
        assert!(!v3_part.exists());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_verified_appimage_defers_relaunch_until_post_exit_action() {
        let dir = TempDir::new().expect("tempdir");
        let target = dir.path().join("Ratrix.AppImage");
        let version_dir = dir.path().join("v0.4.7");
        fs::create_dir_all(&version_dir).expect("mkdir version dir");
        let staged_path = version_dir.join("Ratrix-v0.4.7-x86_64.AppImage");
        fs::write(&target, b"old-appimage").expect("write old");
        let payload = b"not-an-elf-sentinel";
        fs::write(&staged_path, payload).expect("write staged");
        let expected_sha256 = ratrix::update_verify::sha256_file_hex(&staged_path).expect("sha");

        let staged = StagedVerifiedUpdate {
            version: "v0.4.7".to_owned(),
            staged_path: staged_path.clone(),
            expected_sha256,
        };
        let action = apply_verified_update_sync(
            &InstallMethod::AppImage {
                path: target.clone(),
            },
            &staged,
        )
        .expect("swap should succeed without attempting to exec sentinel bytes");

        assert_eq!(
            action,
            Some(PostExitUpdateAction::RelaunchExecutable {
                path: target.clone()
            })
        );
        assert_eq!(fs::read(&target).expect("read swapped"), payload);
        assert!(!staged_path.exists(), "staged AppImage must be removed");
        assert!(
            !version_dir.exists(),
            "empty version staging dir must be removed"
        );
        assert!(
            !target.with_extension("AppImage.bak").exists(),
            ".bak file must be removed on success"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn tar_entry_validation_rejects_traversal_absolute_symlinks_and_devices() {
        // Pure line/path validator checks.
        assert!(
            validate_tar_listing_line("-rwxr-xr-x user/user 10 2026-01-01 00:00 pkg/ratrix")
                .is_ok()
        );
        assert!(validate_tar_listing_line("drwxr-xr-x user/user 0 2026-01-01 00:00 pkg/").is_ok());
        for bad_line in [
            "lrwxrwxrwx user/user 0 2026-01-01 00:00 pkg/link -> /etc/passwd",
            "hrw-r--r-- user/user 0 2026-01-01 00:00 pkg/hardlink link to pkg/ratrix",
            "crw-r--r-- root/root 1,3 2026-01-01 00:00 pkg/null",
            "brw-r--r-- root/root 8,0 2026-01-01 00:00 pkg/sda",
            "prw-r--r-- user/user 0 2026-01-01 00:00 pkg/pipe",
        ] {
            assert!(
                validate_tar_listing_line(bad_line).is_err(),
                "must reject: {bad_line}"
            );
        }

        assert!(validate_tar_entry_path("ratrix-v0.4.12/ratrix").is_ok());
        assert!(validate_tar_entry_path("./ratrix").is_ok());
        for bad_path in [
            "/etc/passwd",
            "../evil",
            "ratrix-v0.4.12/../../evil",
            "foo\0bar",
        ] {
            assert!(
                validate_tar_entry_path(bad_path).is_err(),
                "must reject: {bad_path}"
            );
        }

        // End-to-end validation on real crafted .tar.gz archives.
        let dir = TempDir::new().expect("tempdir");
        let build_tar = |name: &str, py_body: &str| -> PathBuf {
            let out = dir.path().join(name);
            let script = format!(
                "import io, tarfile\n\
                 with tarfile.open(r'{}', 'w:gz') as tf:\n{py_body}\n",
                out.display()
            );
            let status = Command::new("python3")
                .args(["-c", &script])
                .status()
                .expect("python3 available");
            assert!(status.success(), "failed building {name}");
            out
        };

        let traversal = build_tar(
            "traversal.tar.gz",
            "    data = b'x'\n    info = tarfile.TarInfo('../evil')\n    info.size = len(data)\n    tf.addfile(info, io.BytesIO(data))",
        );
        assert!(validate_tar_gz_entries(&traversal).is_err());

        let absolute = build_tar(
            "absolute.tar.gz",
            "    data = b'x'\n    info = tarfile.TarInfo('/tmp/evil')\n    info.size = len(data)\n    tf.addfile(info, io.BytesIO(data))",
        );
        assert!(validate_tar_gz_entries(&absolute).is_err());

        let symlink = build_tar(
            "symlink.tar.gz",
            "    info = tarfile.TarInfo('pkg/link')\n    info.type = tarfile.SYMTYPE\n    info.linkname = '/etc/passwd'\n    tf.addfile(info)",
        );
        assert!(validate_tar_gz_entries(&symlink).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn apply_verified_linux_standalone_swaps_binary_updates_desktop_and_cleans_up() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new().expect("tempdir");
        let bin_dir = dir.path().join("bin");
        let data_dir = dir.path().join("data");
        let staging_root = dir.path().join("updates");
        let version_dir = staging_root.join("v0.4.12");
        fs::create_dir_all(&bin_dir).expect("mkdir bin");
        fs::create_dir_all(&data_dir).expect("mkdir data");
        fs::create_dir_all(&version_dir).expect("mkdir version");

        let target_exe = bin_dir.join("ratrix");
        fs::write(&target_exe, b"old-ratrix-binary").expect("write old");

        // Build mock release tarball matching release archive layout.
        let payload_dir = dir.path().join("mock-release");
        let top_dir = payload_dir.join("ratrix-v0.4.12-x86_64-linux");
        fs::create_dir_all(top_dir.join("assets/linux")).expect("mkdir linux");
        fs::create_dir_all(top_dir.join("assets/icons")).expect("mkdir icons");
        let new_bin_bytes = b"new-ratrix-binary-v0.4.12";
        fs::write(top_dir.join("ratrix"), new_bin_bytes).expect("write new bin");
        fs::write(
            top_dir.join("assets/linux/dev.ratrix.Ratrix.desktop"),
            "[Desktop Entry]\nName=Ratrix\nExec=ratrix\nType=Application\n",
        )
        .expect("write desktop");
        fs::write(top_dir.join("assets/icons/ratrix.svg"), b"<svg/>").expect("write svg");
        for size in LINUX_ICON_SIZES {
            fs::write(
                top_dir.join(format!("assets/icons/ratrix-{size}.png")),
                format!("png-{size}"),
            )
            .expect("write png");
        }

        let archive_path = version_dir.join("ratrix-v0.4.12-x86_64-linux.tar.gz");
        let tar_status = Command::new("tar")
            .args(["-czf"])
            .arg(&archive_path)
            .arg("-C")
            .arg(&payload_dir)
            .arg("ratrix-v0.4.12-x86_64-linux")
            .status()
            .expect("tar available");
        assert!(tar_status.success());

        let expected_sha256 = ratrix::update_verify::sha256_file_hex(&archive_path).expect("sha");
        let staged = StagedVerifiedUpdate {
            version: "v0.4.12".to_owned(),
            staged_path: archive_path.clone(),
            expected_sha256,
        };

        let action = apply_verified_linux_standalone(&staged, &target_exe, &data_dir)
            .expect("standalone apply should succeed");
        assert_eq!(
            action,
            Some(PostExitUpdateAction::RelaunchExecutable {
                path: target_exe.clone()
            })
        );

        // Target binary swapped and executable.
        assert_eq!(fs::read(&target_exe).expect("read new"), new_bin_bytes);
        let mode = fs::metadata(&target_exe)
            .expect("meta")
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o755);

        // Desktop entry rewritten and icons installed.
        let desktop_content =
            fs::read_to_string(data_dir.join("applications/dev.ratrix.Ratrix.desktop"))
                .expect("read desktop");
        assert!(
            desktop_content.contains(&format!("Exec={}", target_exe.display())),
            "desktop Exec not rewritten:\n{desktop_content}"
        );
        assert!(data_dir
            .join("icons/hicolor/scalable/apps/ratrix.svg")
            .is_file());
        assert!(data_dir
            .join("icons/hicolor/256x256/apps/ratrix.png")
            .is_file());

        // All transient/staged artifacts cleaned up.
        assert!(!bin_dir.join("ratrix.bak").exists(), ".bak must be removed");
        assert!(!archive_path.exists(), "staged .tar.gz must be removed");
        assert!(!version_dir.exists(), "empty version dir must be removed");
        let leftover_bin: Vec<_> = fs::read_dir(&bin_dir)
            .expect("read bin dir")
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(leftover_bin.len(), 1, "leftover files: {leftover_bin:?}");
    }

    #[test]
    fn prune_obsolete_staged_updates_cleans_old_and_preserves_newer_and_unrelated() {
        let root = TempDir::new().expect("tempdir");

        let older = root.path().join("v0.4.10");
        let equal = root.path().join("v0.4.11");
        let newer = root.path().join("v0.4.12");
        let newer_part_only = root.path().join("v0.4.13");
        let unrelated_dir = root.path().join("notes");
        for d in [&older, &equal, &newer, &newer_part_only, &unrelated_dir] {
            fs::create_dir_all(d).expect("mkdir");
        }

        fs::write(older.join("ratrix-v0.4.10-x86_64-linux.tar.gz"), b"old").expect("write");
        fs::write(equal.join("ratrix-v0.4.11-x86_64-windows-setup.exe"), b"eq").expect("write");
        fs::write(newer.join("ratrix-v0.4.12-x86_64-linux.tar.gz"), b"new").expect("write");
        fs::write(
            newer.join("ratrix-v0.4.12-x86_64-linux.tar.gz.part"),
            b"stale-part",
        )
        .expect("write");
        fs::write(
            newer_part_only.join("ratrix-v0.4.13-x86_64-linux.tar.gz.part"),
            b"only-part",
        )
        .expect("write");
        let top_part = root.path().join("stray.part");
        let unrelated_file = root.path().join("keep-me.txt");
        let unrelated_nested = unrelated_dir.join("keep.txt");
        fs::write(&top_part, b"stray").expect("write");
        fs::write(&unrelated_file, b"keep").expect("write");
        fs::write(&unrelated_nested, b"keep").expect("write");

        // Invalid current_version is a safe no-op.
        prune_obsolete_staged_updates(root.path(), "not-a-semver");
        assert!(older.exists());

        prune_obsolete_staged_updates(root.path(), "0.4.11");
        assert!(!older.exists(), "< current_version dir must be deleted");
        assert!(!equal.exists(), "== current_version dir must be deleted");
        assert!(
            newer.join("ratrix-v0.4.12-x86_64-linux.tar.gz").exists(),
            "> current_version finalized asset must be preserved"
        );
        assert!(
            !newer
                .join("ratrix-v0.4.12-x86_64-linux.tar.gz.part")
                .exists(),
            "stale .part inside newer dir must be removed"
        );
        assert!(
            !newer_part_only.exists(),
            "empty newer dir after .part cleanup must be removed"
        );
        assert!(!top_part.exists(), "top-level .part file must be removed");
        assert!(unrelated_file.exists(), "unrelated file must be preserved");
        assert!(
            unrelated_nested.exists(),
            "unrelated non-semver dir must be preserved"
        );
    }

    #[test]
    fn deferred_restart_state_transitions_and_guards() {
        let relaunch_path = PathBuf::from("/home/user/.local/bin/ratrix");
        let appimage_path = PathBuf::from("/home/user/Ratrix.AppImage");
        let win_installer_path = PathBuf::from("C:/Temp/ratrix-setup.exe");

        // Safe no-op when RestartNow is requested without a completed install.
        let slot: PostExitActionSlot = Arc::new(Mutex::new(None));
        let mut pending: Option<PostExitUpdateAction> = None;
        assert!(!trigger_pending_restart(&mut pending, &slot));
        assert!(slot.lock().expect("lock").is_none());

        // Linux StandaloneBinary success -> InstalledPendingRestart, no immediate quit or slot write.
        let mut status = UpdateUiStatus::default();
        let quit = finish_apply_outcome(
            &InstallMethod::StandaloneBinary,
            TargetOs::Linux,
            "v0.4.12",
            Ok(Some(PostExitUpdateAction::RelaunchExecutable {
                path: relaunch_path.clone(),
            })),
            &mut status,
            &mut pending,
            &slot,
        );
        assert!(!quit);
        assert!(slot.lock().expect("lock").is_none());
        assert_eq!(
            status.download_stage,
            UpdateDownloadStage::InstalledPendingRestart {
                version: "v0.4.12".to_owned()
            }
        );
        assert!(pending.is_some());

        // RestartNow arms slot and triggers quit.
        assert!(trigger_pending_restart(&mut pending, &slot));
        assert_eq!(
            *slot.lock().expect("lock"),
            Some(PostExitUpdateAction::RelaunchExecutable {
                path: relaunch_path
            })
        );
        assert!(pending.is_none());
        // Calling RestartNow a second time is a safe no-op.
        assert!(!trigger_pending_restart(&mut pending, &slot));

        // Linux AppImage success -> InstalledPendingRestart without immediate quit.
        let appimage_slot: PostExitActionSlot = Arc::new(Mutex::new(None));
        let mut appimage_status = UpdateUiStatus::default();
        let appimage_quit = finish_apply_outcome(
            &InstallMethod::AppImage {
                path: appimage_path.clone(),
            },
            TargetOs::Linux,
            "v0.4.13",
            Ok(Some(PostExitUpdateAction::RelaunchExecutable {
                path: appimage_path.clone(),
            })),
            &mut appimage_status,
            &mut pending,
            &appimage_slot,
        );
        assert!(!appimage_quit);
        assert!(appimage_slot.lock().expect("lock").is_none());
        assert_eq!(
            appimage_status.download_stage,
            UpdateDownloadStage::InstalledPendingRestart {
                version: "v0.4.13".to_owned()
            }
        );
        assert_eq!(
            pending,
            Some(PostExitUpdateAction::RelaunchExecutable {
                path: appimage_path
            })
        );

        // Failed install -> Failed, clears pending_relaunch, never enters InstalledPendingRestart.
        let fail_slot: PostExitActionSlot = Arc::new(Mutex::new(None));
        let fail_quit = finish_apply_outcome(
            &InstallMethod::StandaloneBinary,
            TargetOs::Linux,
            "v0.4.14",
            Err("checksum mismatch".to_owned()),
            &mut appimage_status,
            &mut pending,
            &fail_slot,
        );
        assert!(!fail_quit);
        assert!(pending.is_none());
        assert!(fail_slot.lock().expect("lock").is_none());
        assert_eq!(
            appimage_status.download_stage,
            UpdateDownloadStage::Failed {
                message: "checksum mismatch".to_owned()
            }
        );
        assert!(!trigger_pending_restart(&mut pending, &fail_slot));

        // WindowsInstaller also defers restart (never auto-quits), arms silent install-on-quit
        // with relaunch=false, and upgrades to relaunch=true only when [RESTART NOW] is clicked.
        let win_slot: PostExitActionSlot = Arc::new(Mutex::new(None));
        let mut win_status = UpdateUiStatus::default();
        let win_quit = finish_apply_outcome(
            &InstallMethod::WindowsInstaller {
                scope: WindowsInstallScope::PerUser,
            },
            TargetOs::Windows,
            "v0.4.14",
            Ok(Some(PostExitUpdateAction::LaunchWindowsInstaller {
                installer_path: win_installer_path.clone(),
                expected_sha256: "abc".to_owned(),
                scope: WindowsInstallScope::PerUser,
                relaunch: true,
            })),
            &mut win_status,
            &mut pending,
            &win_slot,
        );
        assert!(!win_quit);
        assert_eq!(
            win_status.download_stage,
            UpdateDownloadStage::InstalledPendingRestart {
                version: "v0.4.14".to_owned()
            }
        );
        assert_eq!(
            *win_slot.lock().expect("lock"),
            Some(PostExitUpdateAction::LaunchWindowsInstaller {
                installer_path: win_installer_path.clone(),
                expected_sha256: "abc".to_owned(),
                scope: WindowsInstallScope::PerUser,
                relaunch: false,
            })
        );
        assert!(trigger_pending_restart(&mut pending, &win_slot));
        assert_eq!(
            *win_slot.lock().expect("lock"),
            Some(PostExitUpdateAction::LaunchWindowsInstaller {
                installer_path: win_installer_path.clone(),
                expected_sha256: "abc".to_owned(),
                scope: WindowsInstallScope::PerUser,
                relaunch: true,
            })
        );

        // WindowsInstaller apply failure clears both pending_relaunch and post_exit_slot.
        let win_fail_quit = finish_apply_outcome(
            &InstallMethod::WindowsInstaller {
                scope: WindowsInstallScope::PerUser,
            },
            TargetOs::Windows,
            "v0.4.15",
            Err("installer verification failed".to_owned()),
            &mut win_status,
            &mut pending,
            &win_slot,
        );
        assert!(!win_fail_quit);
        assert!(pending.is_none());
        assert!(win_slot.lock().expect("lock").is_none());
        assert_eq!(
            win_status.download_stage,
            UpdateDownloadStage::Failed {
                message: "installer verification failed".to_owned()
            }
        );
    }

    #[test]
    fn auto_apply_verified_update_transitions_directly_to_installed_pending_restart_and_cleans_on_fail(
    ) {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("rt");

        rt.block_on(async {
            // 1. Success path: Applying -> InstalledPendingRestart (zero intermediate state, no auto-quit).
            let staging_dir = TempDir::new().expect("tempdir");
            let tag_dir = staging_dir.path().join("v0.5.1");
            fs::create_dir_all(&tag_dir).expect("mkdir");
            let staged_path = tag_dir.join("ratrix-v0.5.1-x86_64-linux.tar.gz");
            fs::write(&staged_path, b"verified-payload").expect("write");

            let (evt_tx, evt_rx) = flume::bounded::<UpdateUiEvent>(8);
            let slot: PostExitActionSlot = Arc::new(Mutex::new(None));
            let mut pending: Option<PostExitUpdateAction> = None;
            let mut status = UpdateUiStatus {
                available_version: Some("v0.5.1".to_owned()),
                supports_in_app_download: true,
                download_stage: UpdateDownloadStage::VerifyingChecksum,
                ..Default::default()
            };
            let staged = StagedVerifiedUpdate {
                version: "v0.5.1".to_owned(),
                staged_path: staged_path.clone(),
                expected_sha256: "abc".to_owned(),
            };
            let target_exe = staging_dir.path().join("ratrix");
            let target_clone = target_exe.clone();
            let should_quit = auto_apply_verified_update(
                &InstallMethod::StandaloneBinary,
                TargetOs::Linux,
                staged,
                staging_dir.path(),
                &mut status,
                &mut pending,
                &slot,
                &evt_tx,
                move |_method, _staged| {
                    Ok(Some(PostExitUpdateAction::RelaunchExecutable {
                        path: target_clone,
                    }))
                },
            )
            .await;
            assert!(!should_quit);
            assert!(pending.is_some());
            assert!(slot.lock().expect("lock").is_none());

            let first = evt_rx.try_recv().expect("Applying event");
            let second = evt_rx.try_recv().expect("InstalledPendingRestart event");
            assert!(evt_rx.try_recv().is_err(), "no extra intermediate events");
            match first {
                UpdateUiEvent::StatusUpdated(s) => {
                    assert_eq!(s.download_stage, UpdateDownloadStage::Applying);
                }
                other => panic!("expected Applying status update, got {other:?}"),
            }
            match second {
                UpdateUiEvent::StatusUpdated(s) => {
                    assert_eq!(
                        s.download_stage,
                        UpdateDownloadStage::InstalledPendingRestart {
                            version: "v0.5.1".to_owned()
                        }
                    );
                }
                other => panic!("expected InstalledPendingRestart update, got {other:?}"),
            }

            // 2. Failure path: Applying -> Failed, cleans up staged & .part files, no restart armed.
            let fail_root = TempDir::new().expect("tempdir");
            let fail_tag_dir = fail_root.path().join("v0.5.2");
            fs::create_dir_all(&fail_tag_dir).expect("mkdir");
            let fail_staged = fail_tag_dir.join("ratrix-v0.5.2-x86_64-linux.tar.gz");
            let fail_part = fail_tag_dir.join("ratrix-v0.5.2-x86_64-linux.tar.gz.part");
            fs::write(&fail_staged, b"bad-payload").expect("write staged");
            fs::write(&fail_part, b"partial-payload").expect("write part");

            let (fail_tx, fail_rx) = flume::bounded::<UpdateUiEvent>(8);
            let fail_slot: PostExitActionSlot = Arc::new(Mutex::new(None));
            let mut fail_pending: Option<PostExitUpdateAction> = None;
            let mut fail_status = UpdateUiStatus {
                available_version: Some("v0.5.2".to_owned()),
                supports_in_app_download: true,
                download_stage: UpdateDownloadStage::VerifyingChecksum,
                ..Default::default()
            };
            let fail_update = StagedVerifiedUpdate {
                version: "v0.5.2".to_owned(),
                staged_path: fail_staged.clone(),
                expected_sha256: "def".to_owned(),
            };
            let fail_quit = auto_apply_verified_update(
                &InstallMethod::StandaloneBinary,
                TargetOs::Linux,
                fail_update,
                fail_root.path(),
                &mut fail_status,
                &mut fail_pending,
                &fail_slot,
                &fail_tx,
                |_method, _staged| Err("SHA-256 mismatch".to_owned()),
            )
            .await;
            assert!(!fail_quit);
            assert!(fail_pending.is_none());
            assert!(fail_slot.lock().expect("lock").is_none());
            assert!(!fail_staged.exists(), "invalid staged file must be removed");
            assert!(!fail_part.exists(), "partial .part file must be removed");
            assert!(
                !fail_tag_dir.exists(),
                "empty failed version dir must be removed"
            );

            let ev1 = fail_rx.try_recv().expect("Applying event");
            let ev2 = fail_rx.try_recv().expect("Failed event");
            assert!(fail_rx.try_recv().is_err());
            assert!(matches!(
                ev1,
                UpdateUiEvent::StatusUpdated(s) if s.download_stage == UpdateDownloadStage::Applying
            ));
            assert!(matches!(
                ev2,
                UpdateUiEvent::StatusUpdated(s)
                    if s.download_stage == UpdateDownloadStage::Failed {
                        message: "SHA-256 mismatch".to_owned()
                    }
            ));
        });
    }
}
