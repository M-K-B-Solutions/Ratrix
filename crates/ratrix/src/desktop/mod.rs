//! Native Linux and Windows desktop tray & notification integration (`SPEC.md` §4.7).
//!
//! Strictly enforces Linux + Windows only (zero macOS code, zero `unsafe`).

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

pub mod icon;
mod theme_watcher;
pub(crate) use ratrix::media_host;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "windows")]
mod windows;

use ratrix_ui::{DesktopBridge, ForegroundTrayInit};

/// Registered Windows `System.AppUserModel.ID` written by `assets/windows/ratrix.iss`.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub const WINDOWS_APP_USER_MODEL_ID: &str = "io.github.m_k_b_solutions.Ratrix";

/// Returns the registered Windows `AppUserModelID` only when Ratrix was installed via the
/// Windows installer (which creates the Start Menu shortcut carrying the matching AUMID).
/// Portable and source builds omit `app_id` so Windows does not silently drop toasts.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
pub fn resolve_windows_notification_app_id(use_registered_aumid: bool) -> Option<&'static str> {
    use_registered_aumid.then_some(WINDOWS_APP_USER_MODEL_ID)
}

/// Starts the platform-native system tray and desktop notification host on `bg_runtime`.
pub fn start_desktop_host(
    bg_runtime: &tokio::runtime::Runtime,
    windows_registered_aumid: bool,
    ringtone_settings: tokio::sync::watch::Receiver<(f32, bool)>,
) -> (
    DesktopBridge,
    Option<ForegroundTrayInit>,
    tokio::task::JoinHandle<()>,
) {
    #[cfg(target_os = "linux")]
    {
        let _ = windows_registered_aumid;
        linux::start_linux_host(bg_runtime, ringtone_settings)
    }
    #[cfg(target_os = "windows")]
    {
        windows::start_windows_host(bg_runtime, windows_registered_aumid, ringtone_settings)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_notification_app_id_only_used_for_registered_installer() {
        assert_eq!(
            resolve_windows_notification_app_id(true),
            Some("io.github.m_k_b_solutions.Ratrix")
        );
        assert_eq!(resolve_windows_notification_app_id(false), None);
    }
}
