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
- `src/wgpu_atlas.rs` (modified, P10 + v0.4.1 — see below)
- `src/atlas_reclaim.rs` (new, v0.4.1, Ratrix-authored, dependency-free; its unit tests run via `tests/gpui_vendor_patches.rs`)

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

## v0.4.1 — Deterministic Stop & Join for Atlas Worker Threads (`src/atlas_reclaim.rs`, `src/wgpu_atlas.rs`)

- Upstream `WgpuAtlas::schedule_reclaim_poll_with` spawned a detached `wgpu-atlas-reclaim` thread
  (truncated to `wgpu-atlas-recl` on Linux) and `WgpuAtlas::drop` only set `stopped = true` without
  waking its sleep or joining it. Ratrix's P10 `wgpu-atlas-recycle-sweep` thread was also detached.
- On exit, a sleeping or in-flight `device.poll(wgpu::PollType::Poll)` could race with `_dl_fini`
  unmapping `libnvidia-glcore.so` and segfault inside the driver.
- `ReclaimController` (dependency-free, `std`-only) owns both workers' `JoinHandle<()>`s (plus any
  retired handles awaiting reap) and replaces uninterruptible `std::thread::sleep` with an
  interruptible `Condvar::wait_timeout`.
- Spawning checks `stopped` under the controller mutex so `request_stop()` / `stop_and_join()` cannot
  miss a racing spawn. `WgpuAtlas::drop` and `WgpuAtlas::handle_device_lost` signal stop under the
  atlas mutex (preserving the global `state -> reclaim` lock order), then join sweep + reclaim +
  retired threads outside all locks before dropping recycled textures or old device/queue handles.
- `schedule_reclaim_poll_with` also skips `queue.on_submitted_work_done` once stopped, and
  `spawn_recycle_sweep` skips `device.poll(Poll)` once stopped.
- Unit tests in `src/atlas_reclaim.rs` run via `tests/gpui_vendor_patches.rs` in `cargo test --workspace`.

## v0.4.14 — Video BindGroup Persistence, 4 MiB MemoryHints Cap & `instance_data` Shrink-Back

- **Stop `gpu-allocator` block ratcheting (`src/wgpu_context.rs`):** native `request_device` uses
  `wgpu::MemoryHints::Manual { suballocated_device_memory_block_size: 4 MiB..4 MiB }` instead of
  `MemoryUsage` (`8..64 MiB` device / `4..32 MiB` host). Large dedicated video textures (`> 4 MiB`:
  720p/1080p/1440p) and `write_texture` staging uploads now receive personal `VkDeviceMemory` blocks
  that free immediately on drop instead of ratcheting retained general blocks (`8->16 MiB` + `4->8 MiB`
  = `+12 MiB` sticky VRAM).
- **Zero-churn dedicated video BindGroup reuse & rapid purge (`src/wgpu_atlas.rs`, `src/wgpu_renderer.rs`,
  `src/atlas_reclaim.rs`):**
  - `RecycledDedicatedTexture` preserves `preferred_index`, `generation`, and `cached_bind_group`.
    `select_recycled_slot_and_generation` restores the exact slot and generation when free (avoiding
    60 Hz `next_texture_generation` bumps and `device.create_bind_group` calls) and falls back to a
    fresh generation on slot collision.
  - `WgpuRendererCore::prepare_texture_bind_groups` retains only active scene `AtlasTextureId`s (zero
    idle `Arc<Texture>` leaks) while reusing `WgpuTextureInfo::cached_bind_group` on recycled hits.
  - `RECYCLED_DEDICATED_TTL` shortened from `2 s` to `350 ms`; `WgpuAtlas::purge_recycled_dedicated()`
    frees recycled video textures immediately on `unconfigure_surface()` / `destroy()`.
- **Idle `instance_data` shrink-back (`src/wgpu_renderer.rs`, `src/atlas_reclaim.rs`):**
  `InstanceBufferShrinkTracker` shrinks oversized `instance_data` buffers/textures back to their
  `2 MiB` baseline once usage remains `<= 50%` of baseline for `60` frames or `2 s` (resetting on
  any spike or grow to prevent thrashing), scheduling a reclaim poll right after submit.
- **2-slot ping-pong `MAP_WRITE | COPY_SRC` video staging pool (`src/atlas_reclaim.rs`,
  `src/wgpu_atlas.rs`):**
  - With the `4 MiB..4 MiB` `MemoryHints::Manual` cap keeping active idle VRAM at `40 MB`,
    per-frame `queue.write_texture` uploads (`>= 4 MiB`) previously triggered fresh personal
    `VkDeviceMemory` allocations, mappings, ~2,025 page faults, and frees at 60 Hz.
  - `VideoStagingPool<wgpu::Buffer>` (bounded to `2` slots, 256-byte row-aligned via
    `compute_staged_upload_layout`) reuses pre-mapped `MAP_WRITE | COPY_SRC` staging buffers for
    dedicated video uploads (`width >= 1024 || height >= 1024`), submits
    `encoder.copy_buffer_to_texture(...)` and re-arms `map_async(MapMode::Write)` outside the atlas
    mutex, and falls back to `queue.write_texture` only if both slots are concurrently in flight.
  - Idle staging buffers expire after the same `350 ms` `RECYCLED_DEDICATED_TTL` (drained in
    `before_frame()` and `wgpu-atlas-recycle-sweep`) and are purged immediately in
    `purge_recycled_dedicated()` (invoked by `unconfigure_surface()` / `destroy()`), `clear()`,
    `handle_device_lost()`, and `Drop`, preserving `40 MB` active idle VRAM (`0.00 MB` sticky
    delta) and `0.0 MB` `closed_to_tray` VRAM.
- Unit tests in `src/atlas_reclaim.rs` run via `tests/gpui_vendor_patches.rs` in `cargo test --workspace`.

## v0.5.0 M1 — Hardware-First Adapter Selection, Adapter Logging & Active Renderer Snapshot

- **Strict 3-tier backend & adapter preference (`src/backend_policy.rs`, `src/wgpu_context.rs`,
  `src/wgpu_renderer.rs`):**
  1. **Hardware Vulkan** (`Vulkan`, `reject_software: true`) — discrete/integrated hardware Vulkan,
     still avoiding EGL initialization on Linux when hardware Vulkan succeeds.
  2. **Hardware GL / DX12** (`Gl` on Linux; `Dx12AndGl` on non-Linux; `reject_software: true`).
  3. **Software fallback** (`Gl` `llvmpipe` before `Vulkan` `lavapipe` on Linux Xvfb/headless;
     `VulkanDx12AndGl` on non-Linux) only when `!reject_software` and zero hardware GPUs succeed.
- **Software-name-aware classification (`is_software_adapter`):** rejects both `DeviceType::Cpu`
  and known CPU rasterizer names/drivers (`llvmpipe`, `lavapipe`, `Microsoft Basic Render Driver`,
  `softpipe`, `swrast`, `SwiftShader`, `Mesa Offscreen`) even when a driver reports
  `DeviceType::Other`. Applied in `select_adapter_and_device`, `sort_adapters`, and
  `WgpuRenderer::gpu_specs`.
- **Preserved hybrid-laptop & user-override ordering:** `adapter_sort_key` strictly separates
  hardware from software first, honors `GPUI_DEVICE_ID` on hardware adapters, prefers Hardware
  Vulkan over Hardware GL/DX12, and preserves `compositor_gpu` priority across startup and
  close-to-tray -> reopen `WgpuContext` recreation.
- **Full adapter logging & active-adapter snapshot (`active_gpu_adapter_info`):**
  `select_adapter_and_device` and `from_native_adapter_and_device` log every enumerated adapter
  and the final selected adapter (name, `DeviceType`, backend, vendor/device IDs, `driver`,
  `driver_info`, `software_fallback`) and record a lightweight `ActiveGpuAdapterInfo` snapshot
  (with monotonic `generation`) accessible via `gpui_renderer_wgpu::active_gpu_adapter_info()`
  and re-exported by `gpui_platform_linux`.
- Unit tests in `src/backend_policy.rs` and `tests/gpui_vendor_patches.rs` verify hardware Vulkan
  > hardware GL > software `llvmpipe` > `lavapipe` ordering and tray-recreate telemetry updates.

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
--- a/src/wgpu_atlas.rs
+++ b/src/wgpu_atlas.rs
@@ -10,7 +10,7 @@
 #[cfg(not(target_family = "wasm"))]
 use std::{
     sync::atomic::{AtomicBool, Ordering},
-    time::Duration,
+    time::{Duration, Instant},
 };
 
 use crate::WgpuContext;
@@ -22,11 +22,43 @@
 
 const DEDICATED_TEXTURE_THRESHOLD: i32 = 512;
 const MAX_PACKED_TILES_PER_TEXTURE: u32 = 16_384;
+// RATRIX PATCH (P10): recycle dedicated video-sized (>= 1024x1024) image textures with idle TTL.
+#[cfg(not(target_family = "wasm"))]
+const RECYCLED_DEDICATED_MIN_EDGE: u32 = 1024;
+#[cfg(not(target_family = "wasm"))]
+const RECYCLED_DEDICATED_CAP: usize = 2;
+#[cfg(not(target_family = "wasm"))]
+const RECYCLED_DEDICATED_TTL: Duration = Duration::from_secs(2);
 
 fn is_dedicated_size(size: Size<DevicePixels>) -> bool {
     size.width.0 > DEDICATED_TEXTURE_THRESHOLD || size.height.0 > DEDICATED_TEXTURE_THRESHOLD
 }
 
+#[cfg(not(target_family = "wasm"))]
+fn is_recyclable_video_size(size: Size<DevicePixels>) -> bool {
+    size.width.0 >= RECYCLED_DEDICATED_MIN_EDGE as i32
+        && size.height.0 >= RECYCLED_DEDICATED_MIN_EDGE as i32
+}
+
+#[cfg(not(target_family = "wasm"))]
+fn is_recyclable_video_texture(texture: &WgpuAtlasTexture) -> bool {
+    texture.dedicated
+        && texture.is_image
+        && texture.texture.width() >= RECYCLED_DEDICATED_MIN_EDGE
+        && texture.texture.height() >= RECYCLED_DEDICATED_MIN_EDGE
+}
+
+#[cfg(not(target_family = "wasm"))]
+struct RecycledDedicatedTexture {
+    kind: AtlasTextureKind,
+    format: wgpu::TextureFormat,
+    width: u32,
+    height: u32,
+    texture: wgpu::Texture,
+    view: wgpu::TextureView,
+    recycled_at: Instant,
+}
+
 fn device_size_to_etagere(size: Size<DevicePixels>) -> etagere::Size {
     size2(size.width.0, size.height.0)
 }
@@ -47,14 +79,19 @@
 }
 
 pub struct WgpuAtlas {
-    state: Mutex<AtlasState<WgpuAtlasTextures>>,
+    state: Arc<Mutex<AtlasState<WgpuAtlasTextures>>>,
     glyphs_invalidated: AtlasInvalidationFlag,
 }
 
 #[cfg(not(target_family = "wasm"))]
 impl Drop for WgpuAtlas {
     fn drop(&mut self) {
-        self.state.lock().backend.reclaim_poll.lock().stopped = true;
+        let recycled = {
+            let mut lock = self.state.lock();
+            lock.backend.reclaim_poll.lock().stopped = true;
+            std::mem::take(&mut lock.backend.recycled_dedicated)
+        };
+        drop(recycled);
     }
 }
 
@@ -74,6 +111,12 @@
     dropped_textures: bool,
     dropped_texture_count: u64,
     #[cfg(not(target_family = "wasm"))]
+    recycled_dedicated: Vec<RecycledDedicatedTexture>,
+    #[cfg(not(target_family = "wasm"))]
+    recycled_hits: u64,
+    #[cfg(not(target_family = "wasm"))]
+    recycle_sweep_running: bool,
+    #[cfg(not(target_family = "wasm"))]
     reclaim_poll: Arc<Mutex<ReclaimPollState>>,
 }
 
@@ -101,11 +144,17 @@
             dropped_textures: false,
             dropped_texture_count: 0,
             #[cfg(not(target_family = "wasm"))]
+            recycled_dedicated: Vec::new(),
+            #[cfg(not(target_family = "wasm"))]
+            recycled_hits: 0,
+            #[cfg(not(target_family = "wasm"))]
+            recycle_sweep_running: false,
+            #[cfg(not(target_family = "wasm"))]
             reclaim_poll: Arc::new(Mutex::new(ReclaimPollState::default())),
         });
         let glyphs_invalidated = state.glyphs_invalidated_flag();
         WgpuAtlas {
-            state: Mutex::new(state),
+            state: Arc::new(Mutex::new(state)),
             glyphs_invalidated,
         }
     }
@@ -119,6 +168,18 @@
     }
 
     pub fn before_frame(&self) {
+        #[cfg(not(target_family = "wasm"))]
+        let expired = {
+            let mut lock = self.state.lock();
+            let expired = lock
+                .backend
+                .drain_expired_recycled_dedicated(Instant::now());
+            lock.backend.flush_uploads();
+            expired
+        };
+        #[cfg(not(target_family = "wasm"))]
+        drop(expired);
+        #[cfg(target_family = "wasm")]
         self.state.lock().backend.flush_uploads();
     }
 
@@ -242,9 +303,94 @@
         })
     }
 
+    #[cfg(not(target_family = "wasm"))]
+    fn spawn_recycle_sweep(&self) {
+        let weak_state = Arc::downgrade(&self.state);
+        let generation_poll = Arc::clone(&self.state.lock().backend.reclaim_poll);
+        if let Err(error) = std::thread::Builder::new()
+            .name("wgpu-atlas-recycle-sweep".to_owned())
+            .spawn(move || {
+                loop {
+                    let Some(state) = weak_state.upgrade() else {
+                        return;
+                    };
+                    let (expired, reclaim_targets, next_sleep) = {
+                        let mut lock = state.lock();
+                        if !Arc::ptr_eq(&lock.backend.reclaim_poll, &generation_poll) {
+                            return;
+                        }
+                        if lock.backend.reclaim_poll.lock().stopped {
+                            lock.backend.recycle_sweep_running = false;
+                            return;
+                        }
+                        let now = Instant::now();
+                        let expired = lock.backend.drain_expired_recycled_dedicated(now);
+                        let reclaim_targets = (!expired.is_empty()).then(|| {
+                            (
+                                Arc::clone(&lock.backend.device),
+                                Arc::clone(&lock.backend.queue),
+                                Arc::clone(&lock.backend.reclaim_poll),
+                            )
+                        });
+                        let next_sleep = lock.backend.recycled_dedicated.first().map(|entry| {
+                            RECYCLED_DEDICATED_TTL
+                                .saturating_sub(now.duration_since(entry.recycled_at))
+                        });
+                        if next_sleep.is_none() {
+                            lock.backend.recycle_sweep_running = false;
+                        }
+                        (expired, reclaim_targets, next_sleep)
+                    };
+                    // Drop recycled `wgpu::Texture`s outside the atlas mutex.
+                    drop(expired);
+                    drop(state);
+
+                    if let Some((device, queue, reclaim_poll)) = reclaim_targets {
+                        match device.poll(wgpu::PollType::Poll) {
+                            Ok(wgpu::PollStatus::QueueEmpty) => {}
+                            Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim_poll),
+                            Err(error) => {
+                                log::debug!("wgpu atlas recycle sweep poll skipped: {error}")
+                            }
+                        }
+                    }
+
+                    let Some(dur) = next_sleep else {
+                        return;
+                    };
+                    std::thread::sleep(dur.max(Duration::from_millis(1)));
+                }
+            })
+        {
+            log::warn!("failed to spawn wgpu atlas recycle sweep thread: {error}");
+            self.state.lock().backend.recycle_sweep_running = false;
+        }
+    }
+
     /// Clears all cached textures and tiles, forcing them to be recreated.
     /// Use this for incremental recovery when the device is still valid.
     pub fn clear(&self) {
+        #[cfg(not(target_family = "wasm"))]
+        let recycled = {
+            let mut lock = self.state.lock();
+            let mut recycled = Vec::new();
+            lock.clear(|textures| {
+                recycled = std::mem::take(&mut textures.recycled_dedicated);
+                textures.dropped_textures |=
+                    textures.storage.has_live_textures() || !recycled.is_empty();
+                if !recycled.is_empty() {
+                    textures.dropped_texture_count = textures
+                        .dropped_texture_count
+                        .wrapping_add(recycled.len() as u64);
+                }
+                textures.storage = WgpuAtlasStorage::default();
+                textures.pending_uploads.clear();
+            });
+            recycled
+        };
+        #[cfg(not(target_family = "wasm"))]
+        drop(recycled);
+        #[cfg(target_family = "wasm")]
         self.state.lock().clear(|textures| {
             textures.dropped_textures |= textures.storage.has_live_textures();
             textures.storage = WgpuAtlasStorage::default();
@@ -255,6 +401,27 @@
     /// Handles device lost by clearing all textures and cached tiles.
     /// The atlas will lazily recreate textures as needed on subsequent frames.
     pub fn handle_device_lost(&self, context: &WgpuContext) {
+        #[cfg(not(target_family = "wasm"))]
+        let recycled = {
+            let mut lock = self.state.lock();
+            let mut recycled = Vec::new();
+            lock.clear(|textures| {
+                recycled = std::mem::take(&mut textures.recycled_dedicated);
+                textures.device = context.device.clone();
+                textures.queue = context.queue.clone();
+                textures.color_texture_format = context.color_texture_format();
+                textures.storage = WgpuAtlasStorage::default();
+                textures.pending_uploads.clear();
+                textures.dropped_textures = false;
+                textures.reclaim_poll.lock().stopped = true;
+                textures.reclaim_poll = Arc::new(Mutex::new(ReclaimPollState::default()));
+                textures.recycle_sweep_running = false;
+            });
+            recycled
+        };
+        #[cfg(not(target_family = "wasm"))]
+        drop(recycled);
+        #[cfg(target_family = "wasm")]
         self.state.lock().clear(|textures| {
             textures.device = context.device.clone();
             textures.queue = context.queue.clone();
@@ -262,11 +429,6 @@
             textures.storage = WgpuAtlasStorage::default();
             textures.pending_uploads.clear();
             textures.dropped_textures = false;
-            #[cfg(not(target_family = "wasm"))]
-            {
-                textures.reclaim_poll.lock().stopped = true;
-                textures.reclaim_poll = Arc::new(Mutex::new(ReclaimPollState::default()));
-            }
         });
     }
 }
@@ -282,52 +444,84 @@
 
     fn remove(&self, key: &AtlasKey) {
         #[cfg(not(target_family = "wasm"))]
-        let reclaim_targets = {
+        let (reclaim_targets, start_sweep) = {
             let mut lock = self.state.lock();
             let dropped_before = lock.backend.dropped_texture_count;
             lock.remove(key);
-            (lock.backend.dropped_texture_count != dropped_before).then(|| {
-                (
-                    Arc::clone(&lock.backend.device),
-                    Arc::clone(&lock.backend.queue),
-                    Arc::clone(&lock.backend.reclaim_poll),
-                )
-            })
+            let reclaim_targets =
+                (lock.backend.dropped_texture_count != dropped_before).then(|| {
+                    (
+                        Arc::clone(&lock.backend.device),
+                        Arc::clone(&lock.backend.queue),
+                        Arc::clone(&lock.backend.reclaim_poll),
+                    )
+                });
+            let start_sweep = if !lock.backend.recycled_dedicated.is_empty()
+                && !lock.backend.recycle_sweep_running
+                && !lock.backend.reclaim_poll.lock().stopped
+            {
+                lock.backend.recycle_sweep_running = true;
+                true
+            } else {
+                false
+            };
+            (reclaim_targets, start_sweep)
         };
         #[cfg(target_family = "wasm")]
         self.state.lock().remove(key);
         #[cfg(not(target_family = "wasm"))]
-        if let Some((device, queue, reclaim_poll)) = reclaim_targets {
-            match device.poll(wgpu::PollType::Poll) {
-                Ok(wgpu::PollStatus::QueueEmpty) => {}
-                Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim_poll),
-                Err(error) => log::debug!("wgpu atlas remove poll skipped: {error}"),
+        {
+            if let Some((device, queue, reclaim_poll)) = reclaim_targets {
+                match device.poll(wgpu::PollType::Poll) {
+                    Ok(wgpu::PollStatus::QueueEmpty) => {}
+                    Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim_poll),
+                    Err(error) => log::debug!("wgpu atlas remove poll skipped: {error}"),
+                }
+            }
+            if start_sweep {
+                self.spawn_recycle_sweep();
             }
         }
     }
 
     fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
         #[cfg(not(target_family = "wasm"))]
-        let reclaim_targets = {
+        let (reclaim_targets, start_sweep) = {
             let mut lock = self.state.lock();
             let dropped_before = lock.backend.dropped_texture_count;
             lock.remove_where(predicate);
-            (lock.backend.dropped_texture_count != dropped_before).then(|| {
-                (
-                    Arc::clone(&lock.backend.device),
-                    Arc::clone(&lock.backend.queue),
-                    Arc::clone(&lock.backend.reclaim_poll),
-                )
-            })
+            let reclaim_targets =
+                (lock.backend.dropped_texture_count != dropped_before).then(|| {
+                    (
+                        Arc::clone(&lock.backend.device),
+                        Arc::clone(&lock.backend.queue),
+                        Arc::clone(&lock.backend.reclaim_poll),
+                    )
+                });
+            let start_sweep = if !lock.backend.recycled_dedicated.is_empty()
+                && !lock.backend.recycle_sweep_running
+                && !lock.backend.reclaim_poll.lock().stopped
+            {
+                lock.backend.recycle_sweep_running = true;
+                true
+            } else {
+                false
+            };
+            (reclaim_targets, start_sweep)
         };
         #[cfg(target_family = "wasm")]
         self.state.lock().remove_where(predicate);
         #[cfg(not(target_family = "wasm"))]
-        if let Some((device, queue, reclaim_poll)) = reclaim_targets {
-            match device.poll(wgpu::PollType::Poll) {
-                Ok(wgpu::PollStatus::QueueEmpty) => {}
-                Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim_poll),
-                Err(error) => log::debug!("wgpu atlas remove_where poll skipped: {error}"),
+        {
+            if let Some((device, queue, reclaim_poll)) = reclaim_targets {
+                match device.poll(wgpu::PollType::Poll) {
+                    Ok(wgpu::PollStatus::QueueEmpty) => {}
+                    Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim_poll),
+                    Err(error) => log::debug!("wgpu atlas remove_where poll skipped: {error}"),
+                }
+            }
+            if start_sweep {
+                self.spawn_recycle_sweep();
             }
         }
     }
@@ -367,6 +561,35 @@
             texture.allocator.deallocate(tile.tile_id.into());
             texture.decrement_ref_count();
             if texture.is_unreferenced() {
+                // RATRIX PATCH (P10): recycle unreferenced >= 1024x1024 dedicated image textures
+                // instead of destroying them and triggering 60 Hz Vulkan free/alloc + device.poll.
+                #[cfg(not(target_family = "wasm"))]
+                if is_recyclable_video_texture(&texture) {
+                    let recycled = RecycledDedicatedTexture {
+                        kind: id.kind,
+                        format: texture.format,
+                        width: texture.texture.width(),
+                        height: texture.texture.height(),
+                        texture: texture.texture,
+                        view: texture.view,
+                        recycled_at: Instant::now(),
+                    };
+                    let mut evicted_count = 0u64;
+                    while self.recycled_dedicated.len() >= RECYCLED_DEDICATED_CAP {
+                        self.recycled_dedicated.remove(0);
+                        evicted_count += 1;
+                    }
+                    if evicted_count > 0 {
+                        self.dropped_textures = true;
+                        self.dropped_texture_count =
+                            self.dropped_texture_count.wrapping_add(evicted_count);
+                    }
+                    self.recycled_dedicated.push(recycled);
+                    self.storage[id.kind]
+                        .free_list
+                        .push(texture.id.index as usize);
+                    return;
+                }
                 self.dropped_textures = true;
                 self.dropped_texture_count = self.dropped_texture_count.wrapping_add(1);
                 self.storage[id.kind]
@@ -448,23 +671,67 @@
             .saturating_mul(size.height.0 as usize)
             .saturating_mul(bytes_per_pixel);
 
-        let texture = self.device.create_texture(&wgpu::TextureDescriptor {
-            label: Some("atlas"),
-            size: wgpu::Extent3d {
-                width: size.width.0 as u32,
-                height: size.height.0 as u32,
-                depth_or_array_layers: 1,
-            },
-            mip_level_count: 1,
-            sample_count: 1,
-            dimension: wgpu::TextureDimension::D2,
-            format,
-            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
-            view_formats: &[],
-            texture_binding_view_dimension: None,
-        });
+        #[cfg(not(target_family = "wasm"))]
+        let reused = if dedicated && is_image && is_recyclable_video_size(size) {
+            let target_w = size.width.0 as u32;
+            let target_h = size.height.0 as u32;
+            self.recycled_dedicated
+                .iter()
+                .rposition(|entry| {
+                    entry.kind == kind
+                        && entry.format == format
+                        && entry.width == target_w
+                        && entry.height == target_h
+                })
+                .map(|idx| self.recycled_dedicated.remove(idx))
+        } else {
+            None
+        };
+
+        #[cfg(not(target_family = "wasm"))]
+        let (texture, view) = if let Some(entry) = reused {
+            self.recycled_hits = self.recycled_hits.wrapping_add(1);
+            (entry.texture, entry.view)
+        } else {
+            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
+                label: Some("atlas"),
+                size: wgpu::Extent3d {
+                    width: size.width.0 as u32,
+                    height: size.height.0 as u32,
+                    depth_or_array_layers: 1,
+                },
+                mip_level_count: 1,
+                sample_count: 1,
+                dimension: wgpu::TextureDimension::D2,
+                format,
+                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
+                view_formats: &[],
+                texture_binding_view_dimension: None,
+            });
+            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
+            (texture, view)
+        };
 
-        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
+        #[cfg(target_family = "wasm")]
+        let (texture, view) = {
+            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
+                label: Some("atlas"),
+                size: wgpu::Extent3d {
+                    width: size.width.0 as u32,
+                    height: size.height.0 as u32,
+                    depth_or_array_layers: 1,
+                },
+                mip_level_count: 1,
+                sample_count: 1,
+                dimension: wgpu::TextureDimension::D2,
+                format,
+                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
+                view_formats: &[],
+                texture_binding_view_dimension: None,
+            });
+            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
+            (texture, view)
+        };
 
         let texture_list = &mut self.storage[kind];
         let index = texture_list.free_list.pop();
@@ -504,6 +771,28 @@
         }
     }
 
+    #[cfg(not(target_family = "wasm"))]
+    fn drain_expired_recycled_dedicated(&mut self, now: Instant) -> Vec<RecycledDedicatedTexture> {
+        let mut expired = Vec::new();
+        let mut idx = 0;
+        while idx < self.recycled_dedicated.len() {
+            if now.duration_since(self.recycled_dedicated[idx].recycled_at)
+                >= RECYCLED_DEDICATED_TTL
+            {
+                expired.push(self.recycled_dedicated.remove(idx));
+            } else {
+                idx += 1;
+            }
+        }
+        if !expired.is_empty() {
+            self.dropped_textures = true;
+            self.dropped_texture_count = self
+                .dropped_texture_count
+                .wrapping_add(expired.len() as u64);
+        }
+        expired
+    }
+
     fn upload_texture(
         &mut self,
         id: AtlasTextureId,
@@ -511,6 +800,39 @@
         bounds: Bounds<DevicePixels>,
         bytes: &[u8],
     ) {
+        // RATRIX PATCH (P10): write dedicated textures directly so video frames skip the
+        // per-frame `Vec<u8>` clone in `pending_uploads` (`Cow::Borrowed` on Bgra8Unorm).
+        if let Some(texture) = self.storage.get(id)
+            && texture.dedicated
+        {
+            let data = swizzle_upload_data(bytes, texture.format);
+            let bytes_per_pixel = texture.bytes_per_pixel();
+            self.queue.write_texture(
+                wgpu::TexelCopyTextureInfo {
+                    texture: &texture.texture,
+                    mip_level: 0,
+                    origin: wgpu::Origin3d {
+                        x: bounds.origin.x.0 as u32,
+                        y: bounds.origin.y.0 as u32,
+                        z: 0,
+                    },
+                    aspect: wgpu::TextureAspect::All,
+                },
+                &data,
+                wgpu::TexelCopyBufferLayout {
+                    offset: 0,
+                    bytes_per_row: Some(bounds.size.width.0 as u32 * bytes_per_pixel as u32),
+                    rows_per_image: None,
+                },
+                wgpu::Extent3d {
+                    width: bounds.size.width.0 as u32,
+                    height: bounds.size.height.0 as u32,
+                    depth_or_array_layers: 1,
+                },
+            );
+            return;
+        }
+
         let data = self
             .storage
             .get(id)
@@ -1090,4 +1412,149 @@
         assert!(!atlas.take_glyphs_invalidated());
         Ok(())
     }
+
+    #[test]
+    fn video_sized_dedicated_textures_reuse_pool_with_new_generation() -> anyhow::Result<()> {
+        let (device, queue) = test_device_and_queue()?;
+        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
+        let size = Size {
+            width: DevicePixels(1024),
+            height: DevicePixels(1024),
+        };
+        let bytes = vec![0x22u8; 1024 * 1024 * 4];
+        let make_key = |id| {
+            AtlasKey::Image(RenderImageParams {
+                image_id: ImageId(id),
+                frame_index: 0,
+            })
+        };
+
+        let first = atlas
+            .get_or_insert_with(make_key(1), &mut || {
+                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
+            })?
+            .context("first video tile")?;
+        let first_gen = atlas
+            .get_texture_info(first.texture_id)
+            .context("first info")?
+            .generation;
+        // Dedicated video upload goes directly to queue.write_texture, skipping pending_uploads.
+        assert!(atlas.state.lock().backend.pending_uploads.is_empty());
+
+        atlas.remove(&make_key(1));
+        assert!(atlas.get_texture_info(first.texture_id).is_none());
+        assert!(!atlas.take_dropped_textures());
+        assert_eq!(atlas.state.lock().backend.recycled_dedicated.len(), 1);
+
+        let second = atlas
+            .get_or_insert_with(make_key(2), &mut || {
+                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
+            })?
+            .context("second video tile")?;
+        let second_gen = atlas
+            .get_texture_info(second.texture_id)
+            .context("second info")?
+            .generation;
+
+        assert_eq!(second.texture_id, first.texture_id);
+        assert_ne!(second_gen, first_gen);
+        assert_eq!(atlas.state.lock().backend.recycled_hits, 1);
+        assert!(atlas.state.lock().backend.recycled_dedicated.is_empty());
+        assert!(atlas.state.lock().backend.pending_uploads.is_empty());
+        Ok(())
+    }
+
+    #[test]
+    fn video_texture_pool_caps_at_two_and_evicts_oldest() -> anyhow::Result<()> {
+        let (device, queue) = test_device_and_queue()?;
+        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
+        let make_key = |id| {
+            AtlasKey::Image(RenderImageParams {
+                image_id: ImageId(id),
+                frame_index: 0,
+            })
+        };
+        let insert_and_remove = |id: usize, w: i32, h: i32| -> anyhow::Result<()> {
+            let size = Size {
+                width: DevicePixels(w),
+                height: DevicePixels(h),
+            };
+            let bytes = vec![0u8; (w as usize) * (h as usize) * 4];
+            let key = make_key(id);
+            atlas
+                .get_or_insert_with(key.clone(), &mut || {
+                    Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
+                })?
+                .context("tile allocated")?;
+            atlas.remove(&key);
+            Ok(())
+        };
+
+        insert_and_remove(1, 1024, 1024)?;
+        insert_and_remove(2, 1280, 1024)?;
+        assert!(!atlas.take_dropped_textures());
+        assert_eq!(atlas.state.lock().backend.recycled_dedicated.len(), 2);
+
+        // Third distinct resolution evicts the oldest (1024x1024) and marks dropped_textures.
+        insert_and_remove(3, 1920, 1080)?;
+        assert!(atlas.take_dropped_textures());
+        let lock = atlas.state.lock();
+        assert_eq!(
+            lock.backend.recycled_dedicated.len(),
+            RECYCLED_DEDICATED_CAP
+        );
+        assert_eq!(lock.backend.recycled_dedicated[0].width, 1280);
+        assert_eq!(lock.backend.recycled_dedicated[1].width, 1920);
+        Ok(())
+    }
+
+    #[test]
+    fn video_texture_pool_drops_on_ttl_sweep_and_clear() -> anyhow::Result<()> {
+        let (device, queue) = test_device_and_queue()?;
+        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
+        let size = Size {
+            width: DevicePixels(1024),
+            height: DevicePixels(1024),
+        };
+        let bytes = vec![0u8; 1024 * 1024 * 4];
+        let key1 = AtlasKey::Image(RenderImageParams {
+            image_id: ImageId(1),
+            frame_index: 0,
+        });
+        let key2 = AtlasKey::Image(RenderImageParams {
+            image_id: ImageId(2),
+            frame_index: 0,
+        });
+
+        // 1. Expired entries are reclaimed by drain_expired_recycled_dedicated / before_frame.
+        atlas
+            .get_or_insert_with(key1.clone(), &mut || {
+                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
+            })?
+            .context("tile 1")?;
+        atlas.remove(&key1);
+        assert!(!atlas.take_dropped_textures());
+        {
+            let mut lock = atlas.state.lock();
+            lock.backend.recycled_dedicated[0].recycled_at =
+                Instant::now() - RECYCLED_DEDICATED_TTL - Duration::from_millis(10);
+        }
+        atlas.before_frame();
+        assert!(atlas.state.lock().backend.recycled_dedicated.is_empty());
+        assert!(atlas.take_dropped_textures());
+
+        // 2. clear() drops non-expired recycled entries immediately and marks dropped_textures.
+        atlas
+            .get_or_insert_with(key2.clone(), &mut || {
+                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
+            })?
+            .context("tile 2")?;
+        atlas.remove(&key2);
+        assert_eq!(atlas.state.lock().backend.recycled_dedicated.len(), 1);
+        assert!(!atlas.take_dropped_textures());
+        atlas.clear();
+        assert!(atlas.state.lock().backend.recycled_dedicated.is_empty());
+        assert!(atlas.take_dropped_textures());
+        Ok(())
+    }
 }
```
