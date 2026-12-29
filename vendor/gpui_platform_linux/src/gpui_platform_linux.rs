#![cfg(any(target_os = "linux", target_os = "freebsd"))]
mod linux;

// RATRIX PATCH: re-export thread-safe external xdg_activation_v1 token handoff.
pub use linux::{current_platform, linux_platform, set_pending_activation_token};

// RATRIX PATCH (v0.5.0 M1): re-export active GPUI wgpu adapter snapshot for Settings -> Graphics
// and startup/tray-restore adapter logging.
#[cfg(any(feature = "wayland", feature = "x11"))]
pub use gpui_renderer_wgpu::{
    ActiveGpuAdapterInfo, EnumeratedGpuAdapterInfo, active_gpu_adapter_info,
};
