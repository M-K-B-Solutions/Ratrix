# RATRIX PATCH: gpui_renderer_wgpu — Vulkan-first backend selection (Linux)

Vendored for Ratrix P02 Step D-2 (idle footprint). Wired in the workspace `Cargo.toml` via `[patch.crates-io]`.

| | |
|---|---|
| Upstream crate | `gpui_renderer_wgpu` `0.3.0` from crates.io |
| crates.io checksum | `4e18c61ed6fc8c58788a14d847138a601f80e35298c7a51c03e5063624ab1a60` |
| Upstream source | https://github.com/zed-industries/gpui, commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`, `crates/gpui_renderer_wgpu` |
| License | `Apache-2.0`, unchanged (`LICENSE-APACHE`). Modified files carry `RATRIX PATCH` notices. |

Removed from the registry copy: `.cargo-ok`, `.cargo_vcs_info.json`, `Cargo.toml.orig`, `Cargo.lock`.
Everything else is byte-identical to the published crate, including the normalized `Cargo.toml`.

## Why

Upstream creates each window's `wgpu::Instance` with `Backends::VULKAN | Backends::GL`. Enabling GL makes
wgpu load and initialize EGL even when the Vulkan adapter is selected. On NVIDIA that maps `libnvidia-eglcore.so`
and friends (~28 MiB RSS, ~2 MiB VRAM, ~16 FDs) for a backend Ratrix never renders with.

## What changed

- On Linux, the shared GPU context is first created from a **Vulkan-only** instance that rejects CPU (software)
  adapters. If that yields no adapter, no device or no configurable surface, the **unmodified upstream
  `VULKAN | GL` path** runs as the fallback (same adapter sorting, same `reject_software` as upstream).
  Rejecting software adapters on the Vulkan attempt keeps VMs with only lavapipe on their hardware GL driver.
- Applies to first-window creation (`WgpuRenderer::new`) and device-loss recovery (`WgpuRenderer::recover`,
  which keeps rejecting software adapters on every attempt, as upstream does).
- Other targets (FreeBSD) and the headless/bench paths are unchanged (`WgpuContext::instance` is untouched).
- Each attempt builds its own instance and surface, because a surface only works with the instance it came from.
  A fallback is logged as `warn`: `No usable GPU context with Vulkan backends, falling back: ...`.
- `WgpuContext::new_with_options` became `pub(crate)` (was private).

Files:
- `src/backend_policy.rs` (new, Ratrix-authored, dependency-free; its unit tests run via `tests/gpui_vendor_patches.rs`)
- `src/gpui_renderer_wgpu.rs` (modified)
- `src/wgpu_context.rs` (modified)
- `src/wgpu_renderer.rs` (modified)
- `src/wgpu_atlas.rs` (modified, P10 — see below)

## P10 — Direct Dedicated Upload & Idle-Expiring Video Texture Pool (`src/wgpu_atlas.rs`)

- **Direct `queue.write_texture` for dedicated textures:** in `WgpuAtlasTextures::upload_texture`,
  dedicated textures (`> 512 px` on either edge) upload directly via `swizzle_upload_data(bytes, texture.format)`
  (`Cow::Borrowed` on `Bgra8Unorm`), bypassing `pending_uploads` and eliminating the ~8.29 MiB per-frame
  `Vec<u8>` clone for 1080p video frames. Non-dedicated packed atlas tiles keep `pending_uploads`.
- **Bounded idle-expiring pool for video-sized dedicated image textures (`>= 1024×1024`):**
  - `remove()` moves unreferenced dedicated image textures with `width >= 1024 && height >= 1024`
    (matching `VideoViewport::MIN_ATLAS_EDGE_PX`) into `recycled_dedicated` (cap = `2`, FIFO eviction
    marks `dropped_textures` and increments `dropped_texture_count`) without firing 60 Hz `device.poll(Poll)`.
  - `push_texture()` reuses exact `(kind, format, width, height)` matches while still assigning a fresh
    `generation` so `CachedTextureBindGroup` remains sound.
  - Expired entries (`RECYCLED_DEDICATED_TTL = 2 s`) are reclaimed in `before_frame()` and by a
    single-flight `wgpu-atlas-recycle-sweep` thread (non-wasm) that holds `Weak` state, drops expired
    `wgpu::Texture`s outside the mutex, polls the device if needed, guards against device-lost generation
    mismatch, and exits immediately once the pool is empty. `clear()`, `handle_device_lost()`, and `Drop`
    drain the pool immediately.
  - Non-video dedicated textures (`700×700`, `1400×300`) retain immediate drop behavior.
  - Unit tests added in `src/wgpu_atlas.rs` covering pool reuse + new generation, cap=2 FIFO eviction,
    and TTL sweep / `clear()` reclamation.

## Tests

This crate is excluded from the workspace and upstream's own test modules need Zed's GPUI `test-support`
setup, so `cargo test -p gpui_renderer_wgpu` cannot run here. The patch logic lives in the dependency-free file listed
above, which `tests/gpui_vendor_patches.rs` compiles unchanged; it runs in `cargo test --workspace`.

## Upgrading GPUI

1. Copy the new release from `~/.cargo/registry/src/*/gpui_renderer_wgpu-<ver>/`, remove the four files above.
2. Re-add the new file(s) unchanged and re-apply the diff below (all hunks are marked `RATRIX PATCH`).
3. If upstream gained an equivalent option, drop this patch and the `[patch.crates-io]` entry instead.
4. Verify with `cargo test -p ratrix-integration-tests --test gpui_vendor_patches --locked`.

## Diff against upstream (modified files)

```diff
--- a/src/gpui_renderer_wgpu.rs
+++ b/src/gpui_renderer_wgpu.rs
@@ -1,3 +1,6 @@
+// RATRIX PATCH (P02 D-2): Vulkan-first backend selection.
+#[cfg(not(target_family = "wasm"))]
+mod backend_policy;
 mod cosmic_text_system;
 mod wgpu_atlas;
 mod wgpu_context;
--- a/src/wgpu_context.rs
+++ b/src/wgpu_context.rs
@@ -149,8 +149,10 @@
         Self::new_with_options(instance, surface, config, compositor_gpu, true)
     }
 
+    // RATRIX PATCH (P02 D-2): crate-visible so `WgpuRenderer` can pick `reject_software` per
+    // backend attempt (was private).
     #[cfg(not(target_family = "wasm"))]
-    fn new_with_options(
+    pub(crate) fn new_with_options(
         instance: wgpu::Instance,
         surface: &wgpu::Surface<'_>,
         config: &WgpuSurfaceConfig,
@@ -495,6 +497,28 @@
             flags: wgpu::InstanceFlags::default(),
             backend_options: wgpu::BackendOptions::default(),
             memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
+            display,
+        })
+    }
+
+    /// RATRIX PATCH (P02 D-2): `instance` with an explicit backend set. `BackendSet::VulkanAndGl`
+    /// is identical to `instance`.
+    #[cfg(not(target_family = "wasm"))]
+    pub(crate) fn instance_with_backends(
+        backends: crate::backend_policy::BackendSet,
+        display: Option<Box<dyn wgpu::wgt::WgpuHasDisplayHandle>>,
+    ) -> wgpu::Instance {
+        let backends = match backends {
+            crate::backend_policy::BackendSet::Vulkan => wgpu::Backends::VULKAN,
+            crate::backend_policy::BackendSet::VulkanAndGl => {
+                wgpu::Backends::VULKAN | wgpu::Backends::GL
+            }
+        };
+        wgpu::Instance::new(wgpu::InstanceDescriptor {
+            backends,
+            flags: wgpu::InstanceFlags::default(),
+            backend_options: wgpu::BackendOptions::default(),
+            memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
             display,
         })
     }
--- a/src/wgpu_renderer.rs
+++ b/src/wgpu_renderer.rs
@@ -309,43 +309,32 @@
             .window_handle()
             .map_err(|e| anyhow::anyhow!("Failed to get window handle: {e}"))?;
 
-        let target = wgpu::SurfaceTargetUnsafe::RawHandle {
-            // Fall back to the display handle already provided via InstanceDescriptor::display.
-            raw_display_handle: None,
-            raw_window_handle: window_handle.as_raw(),
-        };
-
-        // Use the existing context's instance if available, otherwise create a new one.
         // The surface must be created with the same instance that will be used for
         // adapter selection, otherwise wgpu will panic.
-        let instance = gpu_context
-            .borrow()
-            .as_ref()
-            .map(|ctx| ctx.instance.clone())
-            .unwrap_or_else(|| WgpuContext::instance(Some(Box::new(window.clone()))));
-
-        // Safety: The caller guarantees that the window handle is valid for the
+        // Safety (create_surface): The caller guarantees that the window handle is valid for the
         // lifetime of this renderer. In practice, the RawWindow struct is created
         // from the native window handles and the surface is dropped before the window.
-        let surface = unsafe {
-            instance
-                .create_surface_unsafe(target)
-                .map_err(|e| anyhow::anyhow!("Failed to create surface: {e}"))?
-        };
-
         let mut ctx_ref = gpu_context.borrow_mut();
         let surface_configured = ctx_ref.is_none();
-        let context = match ctx_ref.as_mut() {
+        let (context, surface) = match ctx_ref.as_mut() {
+            // Use the existing context's instance.
             Some(context) => {
+                let surface = create_surface(&context.instance, window_handle.as_raw())
+                    .map_err(|e| anyhow::anyhow!("Failed to create surface: {e}"))?;
                 context.check_compatible_with_surface(&surface)?;
-                context
+                (context, surface)
+            }
+            // RATRIX PATCH (P02 D-2): was one `VULKAN | GL` instance; see `backend_policy`.
+            None => {
+                let (context, surface) = create_context_and_surface(
+                    window,
+                    window_handle.as_raw(),
+                    &config,
+                    compositor_gpu,
+                    false,
+                )?;
+                (ctx_ref.insert(context), surface)
             }
-            None => ctx_ref.insert(WgpuContext::new(
-                instance,
-                &surface,
-                &config,
-                compositor_gpu,
-            )?),
         };
 
         let atlas = Arc::new(WgpuAtlas::from_context(context));
@@ -2227,13 +2216,13 @@
             // may need more time to come back (e.g. after suspend/resume).
             std::thread::sleep(std::time::Duration::from_millis(350));
 
-            let instance = WgpuContext::instance(Some(Box::new(window.clone())));
-            let surface = create_surface(&instance, window_handle.as_raw())?;
-            let new_context = WgpuContext::new_rejecting_software(
-                instance,
-                &surface,
+            // RATRIX PATCH (P02 D-2): was one `VULKAN | GL` instance; see `backend_policy`.
+            let (new_context, surface) = create_context_and_surface(
+                window,
+                window_handle.as_raw(),
                 &config,
                 self.compositor_gpu,
+                true,
             )?;
             *gpu_context.borrow_mut() = Some(new_context);
             surface
@@ -2824,6 +2813,50 @@
     }
 }
 
+/// RATRIX PATCH (P02 D-2): creates the shared GPU context and this window's surface, trying
+/// the backend sets from `backend_policy` in order. Each attempt gets its own instance, because
+/// a surface only works with the instance it was created from.
+#[cfg(not(target_family = "wasm"))]
+fn create_context_and_surface<W>(
+    window: &W,
+    raw_window_handle: raw_window_handle::RawWindowHandle,
+    config: &WgpuSurfaceConfig,
+    compositor_gpu: Option<CompositorGpuHint>,
+    reject_software: bool,
+) -> anyhow::Result<(WgpuContext, wgpu::Surface<'static>)>
+where
+    W: HasWindowHandle + HasDisplayHandle + std::fmt::Debug + Send + Sync + Clone + 'static,
+{
+    use crate::backend_policy::{first_usable, surface_backend_attempts};
+
+    let attempts = surface_backend_attempts(cfg!(target_os = "linux"), reject_software);
+    first_usable(
+        &attempts,
+        |attempt| {
+            let instance = WgpuContext::instance_with_backends(
+                attempt.backends,
+                Some(Box::new(window.clone())),
+            );
+            let surface = create_surface(&instance, raw_window_handle)
+                .map_err(|e| anyhow::anyhow!("Failed to create surface: {e}"))?;
+            let context = WgpuContext::new_with_options(
+                instance,
+                &surface,
+                config,
+                compositor_gpu,
+                attempt.reject_software,
+            )?;
+            Ok((context, surface))
+        },
+        |attempt, error| {
+            log::warn!(
+                "No usable GPU context with {:?} backends, falling back: {error:#}",
+                attempt.backends
+            );
+        },
+    )
+}
+
 struct RenderingParameters {
     gamma_ratios: [f32; 4],
     grayscale_enhanced_contrast: f32,
```
