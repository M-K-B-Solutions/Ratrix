// RATRIX PATCH (v0.4.1): deterministic stop + join for wgpu atlas background threads.
#[cfg(not(target_family = "wasm"))]
mod atlas_reclaim;
// RATRIX PATCH (P02 D-2): Vulkan-first backend selection.
#[cfg(not(target_family = "wasm"))]
mod backend_policy;
mod cosmic_text_system;
mod wgpu_atlas;
mod wgpu_context;
mod wgpu_renderer;

pub use cosmic_text_system::*;
pub use wgpu;
pub use wgpu_atlas::*;
pub use wgpu_context::*;
#[cfg(all(
    not(target_family = "wasm"),
    any(test, feature = "bench-support", feature = "test-support")
))]
pub use wgpu_renderer::WgpuHeadlessRenderer;
pub use wgpu_renderer::{GpuContext, WgpuRenderer, WgpuSurfaceConfig};
