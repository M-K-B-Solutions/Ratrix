#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

// RATRIX PATCH: re-export thread-safe external xdg_activation_v1 token handoff.
pub use linux::{current_platform, linux_platform, set_pending_activation_token};
