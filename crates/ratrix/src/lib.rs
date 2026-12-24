//! Library exports for integration testing of Ratrix desktop host modules.

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Ratrix targets Linux and Windows desktop platforms only.");

pub mod logging;
#[path = "desktop/media_host.rs"]
pub mod media_host;
pub mod prefs;
pub mod startup_env;
pub mod update_verify;
