//! Native Linux and Windows desktop tray & notification integration (`SPEC.md` §4.7).
//!
//! Strictly enforces Linux + Windows only (zero macOS code, zero `unsafe`).

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

pub mod icon;
pub(crate) use ratrix::media_host;

#[cfg(target_os = "linux")]
mod linux;

#[cfg(target_os = "windows")]
mod windows;

use ratrix_ui::{DesktopBridge, ForegroundTrayInit};

/// Starts the platform-native system tray and desktop notification host on `bg_runtime`.
pub fn start_desktop_host(
    bg_runtime: &tokio::runtime::Runtime,
) -> (
    DesktopBridge,
    Option<ForegroundTrayInit>,
    tokio::task::JoinHandle<()>,
) {
    #[cfg(target_os = "linux")]
    {
        linux::start_linux_host(bg_runtime)
    }
    #[cfg(target_os = "windows")]
    {
        windows::start_windows_host(bg_runtime)
    }
}
