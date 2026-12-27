use anyhow::{Context as _, Result};
use etagere::{AtlasAllocator, size2};
use gpui::{
    AtlasBackend, AtlasInvalidationFlag, AtlasKey, AtlasState, AtlasTextureId, AtlasTextureKind,
    AtlasTextureList, AtlasTile, Bounds, DevicePixels, PlatformAtlas, Point, Size, TileId,
};
use gpui_util::collections::FxHashMap;
use parking_lot::Mutex;
use std::{borrow::Cow, ops, sync::Arc};
#[cfg(not(target_family = "wasm"))]
use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[cfg(not(target_family = "wasm"))]
use crate::atlas_reclaim::{
    AcquireStagingOutcome, ReclaimController, ReclaimStep, ScheduleOutcome, SweepOutcome,
    VideoStagingPool, VideoStagingSlot, compute_staged_upload_layout,
    select_recycled_slot_and_generation, write_pixels_to_staged_rows,
};
use crate::WgpuContext;

const DEFAULT_ATLAS_SIZE: Size<DevicePixels> = Size {
    width: DevicePixels(1024),
    height: DevicePixels(1024),
};

const DEDICATED_TEXTURE_THRESHOLD: i32 = 512;
const MAX_PACKED_TILES_PER_TEXTURE: u32 = 16_384;
// RATRIX PATCH (P10 / v0.4.14): recycle dedicated video-sized (>= 1024x1024) image textures with
// a short idle TTL (350 ms) so active 15-60 FPS streams reuse GPU textures + BindGroups while
// stopped streams release their personal VkDeviceMemory blocks promptly.
#[cfg(not(target_family = "wasm"))]
const RECYCLED_DEDICATED_MIN_EDGE: u32 = 1024;
#[cfg(not(target_family = "wasm"))]
const RECYCLED_DEDICATED_CAP: usize = 2;
#[cfg(not(target_family = "wasm"))]
const RECYCLED_DEDICATED_TTL: Duration = Duration::from_millis(350);

fn is_dedicated_size(size: Size<DevicePixels>) -> bool {
    size.width.0 > DEDICATED_TEXTURE_THRESHOLD || size.height.0 > DEDICATED_TEXTURE_THRESHOLD
}

#[cfg(not(target_family = "wasm"))]
fn is_recyclable_video_size(size: Size<DevicePixels>) -> bool {
    size.width.0 >= RECYCLED_DEDICATED_MIN_EDGE as i32
        && size.height.0 >= RECYCLED_DEDICATED_MIN_EDGE as i32
}

#[cfg(not(target_family = "wasm"))]
fn is_recyclable_video_texture(texture: &WgpuAtlasTexture) -> bool {
    texture.dedicated
        && texture.is_image
        && texture.texture.width() >= RECYCLED_DEDICATED_MIN_EDGE
        && texture.texture.height() >= RECYCLED_DEDICATED_MIN_EDGE
}

#[cfg(not(target_family = "wasm"))]
fn is_video_staging_upload(texture: &WgpuAtlasTexture, width: u32, height: u32) -> bool {
    texture.dedicated
        && width > 0
        && height > 0
        && (width >= RECYCLED_DEDICATED_MIN_EDGE || height >= RECYCLED_DEDICATED_MIN_EDGE)
}

#[cfg(not(target_family = "wasm"))]
struct PendingStagedSubmit {
    command_buffer: wgpu::CommandBuffer,
    slot: VideoStagingSlot<wgpu::Buffer>,
}

#[cfg(not(target_family = "wasm"))]
struct RecycledDedicatedTexture {
    kind: AtlasTextureKind,
    format: wgpu::TextureFormat,
    width: u32,
    height: u32,
    preferred_index: usize,
    generation: u64,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    cached_bind_group: Option<wgpu::BindGroup>,
    recycled_at: Instant,
}

fn device_size_to_etagere(size: Size<DevicePixels>) -> etagere::Size {
    size2(size.width.0, size.height.0)
}

fn etagere_point_to_device(point: etagere::Point) -> Point<DevicePixels> {
    Point {
        x: DevicePixels(point.x),
        y: DevicePixels(point.y),
    }
}

pub struct WgpuAtlas {
    state: Arc<Mutex<AtlasState<WgpuAtlasTextures>>>,
    glyphs_invalidated: AtlasInvalidationFlag,
}

#[cfg(not(target_family = "wasm"))]
impl Drop for WgpuAtlas {
    fn drop(&mut self) {
        let (recycled, staging, pending_submits, pending_dropped, reclaim) = {
            let mut lock = self.state.lock();
            // RATRIX PATCH (v0.4.1): signal stop under the atlas mutex (matching global lock
            // order), then join background threads outside all locks before dropping textures
            // or the device/queue so no worker races with driver teardown at exit.
            lock.backend.reclaim.request_stop();
            (
                std::mem::take(&mut lock.backend.recycled_dedicated),
                lock.backend.staging_pool.purge(),
                std::mem::take(&mut lock.backend.pending_staged_submits),
                std::mem::take(&mut lock.backend.pending_dropped_staging),
                Arc::clone(&lock.backend.reclaim),
            )
        };
        let report = reclaim.stop_and_join();
        if report.panicked > 0 {
            log::warn!(
                "wgpu atlas worker thread panicked during shutdown ({} panicked)",
                report.panicked
            );
        }
        drop(pending_submits);
        drop(pending_dropped);
        drop(staging);
        drop(recycled);
    }
}

struct PendingUpload {
    bounds: Bounds<DevicePixels>,
    data: Vec<u8>,
}

struct WgpuAtlasTextures {
    device: Arc<wgpu::Device>,
    queue: Arc<wgpu::Queue>,
    max_texture_size: u32,
    color_texture_format: wgpu::TextureFormat,
    storage: WgpuAtlasStorage,
    pending_uploads: FxHashMap<(AtlasTextureId, u32), PendingUpload>,
    next_texture_generation: u64,
    dropped_textures: bool,
    dropped_texture_count: u64,
    #[cfg(not(target_family = "wasm"))]
    recycled_dedicated: Vec<RecycledDedicatedTexture>,
    #[cfg(not(target_family = "wasm"))]
    recycled_hits: u64,
    #[cfg(not(target_family = "wasm"))]
    staging_pool: VideoStagingPool<wgpu::Buffer>,
    #[cfg(not(target_family = "wasm"))]
    pending_staged_submits: Vec<PendingStagedSubmit>,
    #[cfg(not(target_family = "wasm"))]
    pending_dropped_staging: Vec<VideoStagingSlot<wgpu::Buffer>>,
    #[cfg(not(target_family = "wasm"))]
    reclaim: Arc<ReclaimController>,
}

pub struct WgpuTextureInfo {
    pub view: wgpu::TextureView,
    /// Distinguishes new textures that reuse an [`AtlasTextureId`].
    pub generation: u64,
    /// RATRIX PATCH (v0.4.14): cached bind group retained alongside a dedicated video texture
    /// across pool reuse so 60 Hz video frames do not recreate Vulkan descriptor sets.
    pub cached_bind_group: Option<wgpu::BindGroup>,
}

impl WgpuAtlas {
    pub fn new(
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        color_texture_format: wgpu::TextureFormat,
    ) -> Self {
        let max_texture_size = device.limits().max_texture_dimension_2d;
        let state = AtlasState::new(WgpuAtlasTextures {
            device,
            queue,
            max_texture_size,
            color_texture_format,
            storage: WgpuAtlasStorage::default(),
            pending_uploads: FxHashMap::default(),
            next_texture_generation: 0,
            dropped_textures: false,
            dropped_texture_count: 0,
            #[cfg(not(target_family = "wasm"))]
            recycled_dedicated: Vec::new(),
            #[cfg(not(target_family = "wasm"))]
            recycled_hits: 0,
            #[cfg(not(target_family = "wasm"))]
            staging_pool: VideoStagingPool::new(),
            #[cfg(not(target_family = "wasm"))]
            pending_staged_submits: Vec::new(),
            #[cfg(not(target_family = "wasm"))]
            pending_dropped_staging: Vec::new(),
            #[cfg(not(target_family = "wasm"))]
            reclaim: Arc::new(ReclaimController::new()),
        });
        let glyphs_invalidated = state.glyphs_invalidated_flag();
        WgpuAtlas {
            state: Arc::new(Mutex::new(state)),
            glyphs_invalidated,
        }
    }

    pub fn from_context(context: &WgpuContext) -> Self {
        Self::new(
            context.device.clone(),
            context.queue.clone(),
            context.color_texture_format(),
        )
    }

    pub fn before_frame(&self) {
        #[cfg(not(target_family = "wasm"))]
        let (expired_textures, expired_staging, poll_device) = {
            let now = Instant::now();
            let mut lock = self.state.lock();
            let expired_textures = lock.backend.drain_expired_recycled_dedicated(now);
            let expired_staging = lock.backend.drain_expired_staging_buffers(now);
            lock.backend.flush_uploads();
            let poll_device = (lock.backend.staging_pool.has_in_flight()
                && !lock.backend.reclaim.is_stopped())
            .then(|| Arc::clone(&lock.backend.device));
            (expired_textures, expired_staging, poll_device)
        };
        #[cfg(not(target_family = "wasm"))]
        {
            drop(expired_staging);
            drop(expired_textures);
            if let Some(device) = poll_device {
                let _ = device.poll(wgpu::PollType::Poll);
            }
        }
        #[cfg(target_family = "wasm")]
        self.state.lock().backend.flush_uploads();
    }

    pub fn take_dropped_textures(&self) -> bool {
        std::mem::take(&mut self.state.lock().backend.dropped_textures)
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn schedule_reclaim_poll(&self) {
        let (device, queue, reclaim) = {
            let lock = self.state.lock();
            (
                Arc::clone(&lock.backend.device),
                Arc::clone(&lock.backend.queue),
                Arc::clone(&lock.backend.reclaim),
            )
        };
        Self::schedule_reclaim_poll_with(device, queue, reclaim);
    }

    #[cfg(not(target_family = "wasm"))]
    fn schedule_reclaim_poll_with(
        device: Arc<wgpu::Device>,
        queue: Arc<wgpu::Queue>,
        reclaim: Arc<ReclaimController>,
    ) {
        if reclaim.is_stopped() {
            return;
        }
        let done = Arc::new(AtomicBool::new(false));
        queue.on_submitted_work_done({
            let done = Arc::clone(&done);
            move || {
                done.store(true, Ordering::Release);
            }
        });

        let worker_reclaim = Arc::clone(&reclaim);
        match reclaim.schedule_reclaim("wgpu-atlas-reclaim", done, move || {
            let _exit_guard = worker_reclaim.reclaim_exit_guard();
            loop {
                let Some(mut target_done) = worker_reclaim.take_next_pending() else {
                    return;
                };
                let mut delay_ms = 16u64;
                loop {
                    if target_done.load(Ordering::Acquire) {
                        break;
                    }
                    if !worker_reclaim.wait_timeout(Duration::from_millis(delay_ms)) {
                        return;
                    }
                    match device.poll(wgpu::PollType::Poll) {
                        Ok(wgpu::PollStatus::QueueEmpty) => break,
                        Ok(_) => {
                            if target_done.load(Ordering::Acquire) {
                                break;
                            }
                            match worker_reclaim.next_step_after_poll() {
                                ReclaimStep::Stop => return,
                                ReclaimStep::NewTarget(newer_done) => {
                                    target_done = newer_done;
                                    delay_ms = 16;
                                }
                                ReclaimStep::Continue => {
                                    delay_ms = (delay_ms * 2).min(250);
                                }
                            }
                        }
                        Err(error) => {
                            log::debug!("wgpu atlas reclaim poll stopped: {error}");
                            return;
                        }
                    }
                }
            }
        }) {
            Ok(ScheduleOutcome::NoSpawn) => {}
            Ok(ScheduleOutcome::Spawned { finished }) => {
                ReclaimController::join_finished(finished);
            }
            Err(error) => {
                log::warn!("failed to spawn wgpu atlas reclaim thread: {error}");
            }
        }
    }

    /// Returns the view backing `id`, or `None` once every tile in it has been
    /// removed. A scene can still reference such a texture when a cached view
    /// replays a paint from before the image was dropped, so callers must skip
    /// those sprites rather than assume the texture exists.
    pub fn get_texture_info(&self, id: AtlasTextureId) -> Option<WgpuTextureInfo> {
        let lock = self.state.lock();
        let texture = lock.backend.storage.get(id)?;
        Some(WgpuTextureInfo {
            view: texture.view.clone(),
            generation: texture.generation,
            cached_bind_group: texture.cached_bind_group.clone(),
        })
    }

    /// RATRIX PATCH (v0.4.14): caches a created `wgpu::BindGroup` on a dedicated video texture so
    /// subsequent recycled reuses skip `device.create_bind_group(...)`. Dropped automatically with
    /// the texture on eviction/purge/clear so no GPU references leak when idle.
    pub fn set_cached_bind_group(
        &self,
        id: AtlasTextureId,
        generation: u64,
        bind_group: wgpu::BindGroup,
    ) {
        let mut lock = self.state.lock();
        if let Some(texture) = lock.backend.storage.get_mut(id)
            && texture.dedicated
            && texture.is_image
            && texture.generation == generation
        {
            texture.cached_bind_group = Some(bind_group);
        }
    }

    /// RATRIX PATCH (v0.4.14): immediately releases all recycled dedicated video textures and
    /// pooled video staging buffers and schedules GPU reclaim polling so idle/close-to-tray
    /// teardown drops video VRAM without waiting for `RECYCLED_DEDICATED_TTL`.
    #[cfg(not(target_family = "wasm"))]
    pub fn purge_recycled_dedicated(&self) -> usize {
        let (recycled, staging, pending_dropped, reclaim_targets) = {
            let mut lock = self.state.lock();
            let recycled = std::mem::take(&mut lock.backend.recycled_dedicated);
            let staging = lock.backend.staging_pool.purge();
            let pending_dropped = std::mem::take(&mut lock.backend.pending_dropped_staging);
            let total_purged = recycled.len() + staging.len() + pending_dropped.len();
            if total_purged == 0 {
                (recycled, staging, pending_dropped, None)
            } else {
                lock.backend.dropped_textures = true;
                lock.backend.dropped_texture_count = lock
                    .backend
                    .dropped_texture_count
                    .wrapping_add(total_purged as u64);
                let targets = (!lock.backend.reclaim.is_stopped()).then(|| {
                    (
                        Arc::clone(&lock.backend.device),
                        Arc::clone(&lock.backend.queue),
                        Arc::clone(&lock.backend.reclaim),
                    )
                });
                (recycled, staging, pending_dropped, targets)
            }
        };
        let count = recycled.len();
        drop(pending_dropped);
        drop(staging);
        drop(recycled);
        if let Some((device, queue, reclaim)) = reclaim_targets {
            match device.poll(wgpu::PollType::Poll) {
                Ok(wgpu::PollStatus::QueueEmpty) => {}
                Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim),
                Err(error) => log::debug!("wgpu atlas purge poll skipped: {error}"),
            }
        }
        count
    }

    #[cfg(not(target_family = "wasm"))]
    fn spawn_recycle_sweep(&self, generation_reclaim: Arc<ReclaimController>) {
        let weak_state = Arc::downgrade(&self.state);
        let worker_reclaim = Arc::clone(&generation_reclaim);
        match generation_reclaim.spawn_sweep("wgpu-atlas-recycle-sweep", move || {
            let _exit_guard = worker_reclaim.sweep_exit_guard();
            loop {
                let Some(state) = weak_state.upgrade() else {
                    return;
                };
                let (expired_textures, expired_staging, reclaim_targets, next_sleep) = {
                    let mut lock = state.lock();
                    if !Arc::ptr_eq(&lock.backend.reclaim, &worker_reclaim) {
                        return;
                    }
                    if worker_reclaim.is_stopped() {
                        return;
                    }
                    let now = Instant::now();
                    let expired_textures = lock.backend.drain_expired_recycled_dedicated(now);
                    let expired_staging = lock.backend.drain_expired_staging_buffers(now);
                    let reclaim_targets =
                        (!expired_textures.is_empty() || !expired_staging.is_empty()).then(|| {
                            (
                                Arc::clone(&lock.backend.device),
                                Arc::clone(&lock.backend.queue),
                                Arc::clone(&lock.backend.reclaim),
                            )
                        });
                    let next_texture_sleep =
                        lock.backend.recycled_dedicated.first().map(|entry| {
                            RECYCLED_DEDICATED_TTL
                                .saturating_sub(now.duration_since(entry.recycled_at))
                        });
                    let next_staging_sleep = lock
                        .backend
                        .staging_pool
                        .next_expiry_delay(now, RECYCLED_DEDICATED_TTL);
                    let next_sleep = match (next_texture_sleep, next_staging_sleep) {
                        (Some(a), Some(b)) => Some(a.min(b)),
                        (a, b) => a.or(b),
                    };
                    if next_sleep.is_none() {
                        worker_reclaim.clear_sweep_running();
                    }
                    (
                        expired_textures,
                        expired_staging,
                        reclaim_targets,
                        next_sleep,
                    )
                };
                // Drop recycled `wgpu::Texture`s and staging `wgpu::Buffer`s outside the atlas mutex.
                drop(expired_staging);
                drop(expired_textures);
                drop(state);

                if let Some((device, queue, reclaim)) = reclaim_targets
                    && !reclaim.is_stopped()
                {
                    match device.poll(wgpu::PollType::Poll) {
                        Ok(wgpu::PollStatus::QueueEmpty) => {}
                        Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim),
                        Err(error) => {
                            log::debug!("wgpu atlas recycle sweep poll skipped: {error}")
                        }
                    }
                }

                let Some(dur) = next_sleep else {
                    return;
                };
                if !worker_reclaim.wait_timeout(dur.max(Duration::from_millis(1))) {
                    return;
                }
            }
        }) {
            Ok(SweepOutcome::NoSpawn) => {}
            Ok(SweepOutcome::Spawned { finished }) => {
                ReclaimController::join_finished(finished);
            }
            Err(error) => {
                log::warn!("failed to spawn wgpu atlas recycle sweep thread: {error}");
            }
        }
    }

    /// Clears all cached textures and tiles, forcing them to be recreated.
    /// Use this for incremental recovery when the device is still valid.
    pub fn clear(&self) {
        #[cfg(not(target_family = "wasm"))]
        let (recycled, staging, pending_submits, pending_dropped) = {
            let mut lock = self.state.lock();
            let mut recycled = Vec::new();
            let mut staging = Vec::new();
            let mut pending_submits = Vec::new();
            let mut pending_dropped = Vec::new();
            lock.clear(|textures| {
                recycled = std::mem::take(&mut textures.recycled_dedicated);
                staging = textures.staging_pool.purge();
                pending_submits = std::mem::take(&mut textures.pending_staged_submits);
                pending_dropped = std::mem::take(&mut textures.pending_dropped_staging);
                let purged_count =
                    recycled.len() + staging.len() + pending_submits.len() + pending_dropped.len();
                textures.dropped_textures |=
                    textures.storage.has_live_textures() || purged_count > 0;
                if purged_count > 0 {
                    textures.dropped_texture_count = textures
                        .dropped_texture_count
                        .wrapping_add(purged_count as u64);
                }
                textures.storage = WgpuAtlasStorage::default();
                textures.pending_uploads.clear();
            });
            (recycled, staging, pending_submits, pending_dropped)
        };
        #[cfg(not(target_family = "wasm"))]
        {
            drop(pending_submits);
            drop(pending_dropped);
            drop(staging);
            drop(recycled);
        }
        #[cfg(target_family = "wasm")]
        self.state.lock().clear(|textures| {
            textures.dropped_textures |= textures.storage.has_live_textures();
            textures.storage = WgpuAtlasStorage::default();
            textures.pending_uploads.clear();
        });
    }

    /// Handles device lost by clearing all textures and cached tiles.
    /// The atlas will lazily recreate textures as needed on subsequent frames.
    pub fn handle_device_lost(&self, context: &WgpuContext) {
        #[cfg(not(target_family = "wasm"))]
        let (recycled, staging, pending_submits, pending_dropped, old_reclaim, old_device, old_queue) = {
            let mut lock = self.state.lock();
            let mut recycled = Vec::new();
            let mut staging = Vec::new();
            let mut pending_submits = Vec::new();
            let mut pending_dropped = Vec::new();
            let mut old_reclaim = None;
            let mut old_device = None;
            let mut old_queue = None;
            lock.clear(|textures| {
                recycled = std::mem::take(&mut textures.recycled_dedicated);
                staging = textures.staging_pool.purge();
                pending_submits = std::mem::take(&mut textures.pending_staged_submits);
                pending_dropped = std::mem::take(&mut textures.pending_dropped_staging);
                old_device = Some(std::mem::replace(
                    &mut textures.device,
                    context.device.clone(),
                ));
                old_queue = Some(std::mem::replace(
                    &mut textures.queue,
                    context.queue.clone(),
                ));
                textures.color_texture_format = context.color_texture_format();
                textures.storage = WgpuAtlasStorage::default();
                textures.pending_uploads.clear();
                textures.dropped_textures = false;
                let replaced =
                    std::mem::replace(&mut textures.reclaim, Arc::new(ReclaimController::new()));
                replaced.request_stop();
                old_reclaim = Some(replaced);
            });
            (
                recycled,
                staging,
                pending_submits,
                pending_dropped,
                old_reclaim,
                old_device,
                old_queue,
            )
        };
        #[cfg(not(target_family = "wasm"))]
        {
            if let Some(old_reclaim) = old_reclaim {
                let report = old_reclaim.stop_and_join();
                if report.panicked > 0 {
                    log::warn!(
                        "wgpu atlas worker thread panicked during device-lost reset ({} panicked)",
                        report.panicked
                    );
                }
            }
            drop(pending_submits);
            drop(pending_dropped);
            drop(staging);
            drop(recycled);
            drop(old_queue);
            drop(old_device);
        }
        #[cfg(target_family = "wasm")]
        self.state.lock().clear(|textures| {
            textures.device = context.device.clone();
            textures.queue = context.queue.clone();
            textures.color_texture_format = context.color_texture_format();
            textures.storage = WgpuAtlasStorage::default();
            textures.pending_uploads.clear();
            textures.dropped_textures = false;
        });
    }
}

impl PlatformAtlas for WgpuAtlas {
    fn get_or_insert_with<'a>(
        &self,
        key: AtlasKey,
        build: &mut dyn FnMut() -> Result<Option<(Size<DevicePixels>, Cow<'a, [u8]>)>>,
    ) -> Result<Option<AtlasTile>> {
        #[cfg(target_family = "wasm")]
        {
            self.state.lock().get_or_insert_with(key, build)
        }
        #[cfg(not(target_family = "wasm"))]
        {
            let (
                tile_result,
                staged_submits,
                evicted_staging,
                reclaim_targets,
                submit_context,
                sweep_reclaim,
            ) = {
                let mut lock = self.state.lock();
                let tile_result = lock.get_or_insert_with(key, build);
                let staged_submits = std::mem::take(&mut lock.backend.pending_staged_submits);
                let evicted_staging = std::mem::take(&mut lock.backend.pending_dropped_staging);
                let reclaim_targets = (!evicted_staging.is_empty()
                    && !lock.backend.reclaim.is_stopped())
                .then(|| {
                    (
                        Arc::clone(&lock.backend.device),
                        Arc::clone(&lock.backend.queue),
                        Arc::clone(&lock.backend.reclaim),
                    )
                });
                let submit_context = (!staged_submits.is_empty()).then(|| {
                    (
                        Arc::clone(&lock.backend.queue),
                        Arc::clone(&lock.backend.reclaim),
                    )
                });
                let sweep_reclaim = ((!staged_submits.is_empty()
                    || !lock.backend.staging_pool.is_empty()
                    || !lock.backend.recycled_dedicated.is_empty())
                    && !lock.backend.reclaim.is_stopped())
                .then(|| Arc::clone(&lock.backend.reclaim));
                (
                    tile_result,
                    staged_submits,
                    evicted_staging,
                    reclaim_targets,
                    submit_context,
                    sweep_reclaim,
                )
            };

            // Drop evicted staging buffers outside the atlas mutex.
            drop(evicted_staging);

            // Submit staged copy_buffer_to_texture command buffers and re-arm MAP_WRITE outside
            // the atlas mutex so queue submission never contends on atlas state.
            if let Some((queue, expected_reclaim)) = submit_context {
                let mut returned_slots = Vec::with_capacity(staged_submits.len());
                let now = Instant::now();
                for mut staged in staged_submits {
                    let _ = queue.submit(std::iter::once(staged.command_buffer));
                    staged.slot.mark_in_flight(now);
                    let ready = Arc::clone(&staged.slot.ready);
                    let map_failed = Arc::clone(&staged.slot.map_failed);
                    staged
                        .slot
                        .buffer
                        .slice(..)
                        .map_async(wgpu::MapMode::Write, move |result| match result {
                            Ok(()) => ready.store(true, Ordering::Release),
                            Err(_) => map_failed.store(true, Ordering::Release),
                        });
                    returned_slots.push(staged.slot);
                }

                let mut overflow_dropped = Vec::new();
                {
                    let mut lock = self.state.lock();
                    if Arc::ptr_eq(&lock.backend.reclaim, &expected_reclaim)
                        && !lock.backend.reclaim.is_stopped()
                    {
                        for slot in returned_slots {
                            if let Some(dropped) = lock.backend.staging_pool.release(slot) {
                                lock.backend.dropped_textures = true;
                                lock.backend.dropped_texture_count =
                                    lock.backend.dropped_texture_count.wrapping_add(1);
                                overflow_dropped.push(dropped);
                            }
                        }
                    } else {
                        overflow_dropped = returned_slots;
                    }
                }
                drop(overflow_dropped);
            }

            if let Some((device, queue, reclaim)) = reclaim_targets {
                match device.poll(wgpu::PollType::Poll) {
                    Ok(wgpu::PollStatus::QueueEmpty) => {}
                    Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim),
                    Err(error) => log::debug!("wgpu atlas staging evict poll skipped: {error}"),
                }
            }
            if let Some(sweep_reclaim) = sweep_reclaim {
                self.spawn_recycle_sweep(sweep_reclaim);
            }
            tile_result
        }
    }

    fn remove(&self, key: &AtlasKey) {
        #[cfg(not(target_family = "wasm"))]
        let (reclaim_targets, sweep_reclaim) = {
            let mut lock = self.state.lock();
            let dropped_before = lock.backend.dropped_texture_count;
            lock.remove(key);
            let reclaim_targets =
                (lock.backend.dropped_texture_count != dropped_before).then(|| {
                    (
                        Arc::clone(&lock.backend.device),
                        Arc::clone(&lock.backend.queue),
                        Arc::clone(&lock.backend.reclaim),
                    )
                });
            let sweep_reclaim = (!lock.backend.recycled_dedicated.is_empty()
                || !lock.backend.staging_pool.is_empty())
            .then(|| Arc::clone(&lock.backend.reclaim));
            (reclaim_targets, sweep_reclaim)
        };
        #[cfg(target_family = "wasm")]
        self.state.lock().remove(key);
        #[cfg(not(target_family = "wasm"))]
        {
            if let Some((device, queue, reclaim)) = reclaim_targets {
                match device.poll(wgpu::PollType::Poll) {
                    Ok(wgpu::PollStatus::QueueEmpty) => {}
                    Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim),
                    Err(error) => log::debug!("wgpu atlas remove poll skipped: {error}"),
                }
            }
            if let Some(sweep_reclaim) = sweep_reclaim {
                self.spawn_recycle_sweep(sweep_reclaim);
            }
        }
    }

    fn remove_where(&self, predicate: &mut dyn FnMut(&AtlasKey) -> bool) {
        #[cfg(not(target_family = "wasm"))]
        let (reclaim_targets, sweep_reclaim) = {
            let mut lock = self.state.lock();
            let dropped_before = lock.backend.dropped_texture_count;
            lock.remove_where(predicate);
            let reclaim_targets =
                (lock.backend.dropped_texture_count != dropped_before).then(|| {
                    (
                        Arc::clone(&lock.backend.device),
                        Arc::clone(&lock.backend.queue),
                        Arc::clone(&lock.backend.reclaim),
                    )
                });
            let sweep_reclaim = (!lock.backend.recycled_dedicated.is_empty()
                || !lock.backend.staging_pool.is_empty())
            .then(|| Arc::clone(&lock.backend.reclaim));
            (reclaim_targets, sweep_reclaim)
        };
        #[cfg(target_family = "wasm")]
        self.state.lock().remove_where(predicate);
        #[cfg(not(target_family = "wasm"))]
        {
            if let Some((device, queue, reclaim)) = reclaim_targets {
                match device.poll(wgpu::PollType::Poll) {
                    Ok(wgpu::PollStatus::QueueEmpty) => {}
                    Ok(_) => Self::schedule_reclaim_poll_with(device, queue, reclaim),
                    Err(error) => log::debug!("wgpu atlas remove_where poll skipped: {error}"),
                }
            }
            if let Some(sweep_reclaim) = sweep_reclaim {
                self.spawn_recycle_sweep(sweep_reclaim);
            }
        }
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.state.lock().texture_bytes(texture_id)
    }

    fn take_glyphs_invalidated(&self) -> bool {
        self.glyphs_invalidated.take()
    }
}

impl AtlasBackend for WgpuAtlasTextures {
    fn insert(
        &mut self,
        kind: AtlasTextureKind,
        is_image: bool,
        size: Size<DevicePixels>,
        bytes: &[u8],
    ) -> Result<AtlasTile> {
        let tile = self
            .allocate(size, kind, is_image)
            .context("failed to allocate")?;
        self.upload_texture(tile.texture_id, tile.tile_id, tile.bounds, bytes);
        Ok(tile)
    }

    fn remove(&mut self, tile: AtlasTile) {
        let id = tile.texture_id;
        let Some(texture_slot) = self.storage[id.kind].textures.get_mut(id.index as usize) else {
            return;
        };

        if let Some(mut texture) = texture_slot.take() {
            self.pending_uploads.remove(&(id, tile.tile_id.0));
            texture.allocator.deallocate(tile.tile_id.into());
            texture.decrement_ref_count();
            if texture.is_unreferenced() {
                // RATRIX PATCH (P10 / v0.4.14): recycle unreferenced >= 1024x1024 dedicated image
                // textures with their generation and cached BindGroup instead of destroying them
                // and triggering 60 Hz Vulkan free/alloc + BindGroup churn + device.poll.
                #[cfg(not(target_family = "wasm"))]
                if is_recyclable_video_texture(&texture) {
                    let recycled = RecycledDedicatedTexture {
                        kind: id.kind,
                        format: texture.format,
                        width: texture.texture.width(),
                        height: texture.texture.height(),
                        preferred_index: texture.id.index as usize,
                        generation: texture.generation,
                        texture: texture.texture,
                        view: texture.view,
                        cached_bind_group: texture.cached_bind_group,
                        recycled_at: Instant::now(),
                    };
                    let mut evicted_count = 0u64;
                    while self.recycled_dedicated.len() >= RECYCLED_DEDICATED_CAP {
                        self.recycled_dedicated.remove(0);
                        evicted_count += 1;
                    }
                    if evicted_count > 0 {
                        self.dropped_textures = true;
                        self.dropped_texture_count =
                            self.dropped_texture_count.wrapping_add(evicted_count);
                    }
                    self.recycled_dedicated.push(recycled);
                    self.storage[id.kind]
                        .free_list
                        .push(texture.id.index as usize);
                    return;
                }
                self.dropped_textures = true;
                self.dropped_texture_count = self.dropped_texture_count.wrapping_add(1);
                self.storage[id.kind]
                    .free_list
                    .push(texture.id.index as usize);
            } else {
                *texture_slot = Some(texture);
            }
        }
    }

    fn texture_bytes(&self, texture_id: AtlasTextureId) -> usize {
        self.storage
            .get(texture_id)
            .map_or(0, |texture| texture.byte_size)
    }
}

impl WgpuAtlasTextures {
    fn allocate(
        &mut self,
        size: Size<DevicePixels>,
        texture_kind: AtlasTextureKind,
        is_image: bool,
    ) -> Option<AtlasTile> {
        let max_texture_size = self.max_texture_size as i32;
        if size.width.0 <= 0
            || size.height.0 <= 0
            || size.width.0 > max_texture_size
            || size.height.0 > max_texture_size
        {
            return None;
        }
        let dedicated = is_dedicated_size(size);
        if !dedicated {
            let textures = &mut self.storage[texture_kind];

            if let Some(tile) = textures
                .iter_mut()
                .rev()
                .filter(|texture| !texture.dedicated && texture.is_image == is_image)
                .find_map(|texture| texture.allocate(size))
            {
                return Some(tile);
            }
        }

        let texture = self.push_texture(size, texture_kind, dedicated, is_image);
        texture.allocate(size)
    }

    fn push_texture(
        &mut self,
        min_size: Size<DevicePixels>,
        kind: AtlasTextureKind,
        dedicated: bool,
        is_image: bool,
    ) -> &mut WgpuAtlasTexture {
        let max_texture_size = self.max_texture_size as i32;
        let max_atlas_size = Size {
            width: DevicePixels(max_texture_size),
            height: DevicePixels(max_texture_size),
        };

        let size = if dedicated {
            min_size.min(&max_atlas_size)
        } else {
            DEFAULT_ATLAS_SIZE.min(&max_atlas_size)
        };
        let format = match kind {
            AtlasTextureKind::Monochrome => wgpu::TextureFormat::R8Unorm,
            AtlasTextureKind::Subpixel | AtlasTextureKind::Polychrome => self.color_texture_format,
        };
        let bytes_per_pixel = match format {
            wgpu::TextureFormat::R8Unorm => 1usize,
            _ => 4usize,
        };
        let byte_size = (size.width.0 as usize)
            .saturating_mul(size.height.0 as usize)
            .saturating_mul(bytes_per_pixel);

        #[cfg(not(target_family = "wasm"))]
        let reused = if dedicated && is_image && is_recyclable_video_size(size) {
            let target_w = size.width.0 as u32;
            let target_h = size.height.0 as u32;
            self.recycled_dedicated
                .iter()
                .rposition(|entry| {
                    entry.kind == kind
                        && entry.format == format
                        && entry.width == target_w
                        && entry.height == target_h
                })
                .map(|idx| self.recycled_dedicated.remove(idx))
        } else {
            None
        };

        #[cfg(not(target_family = "wasm"))]
        let (texture, view, cached_bind_group, reused_slot) = if let Some(entry) = reused {
            self.recycled_hits = self.recycled_hits.wrapping_add(1);
            (
                entry.texture,
                entry.view,
                entry.cached_bind_group,
                Some((entry.preferred_index, entry.generation)),
            )
        } else {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("atlas"),
                size: wgpu::Extent3d {
                    width: size.width.0 as u32,
                    height: size.height.0 as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            (texture, view, None, None)
        };

        #[cfg(target_family = "wasm")]
        let (texture, view, cached_bind_group) = {
            let texture = self.device.create_texture(&wgpu::TextureDescriptor {
                label: Some("atlas"),
                size: wgpu::Extent3d {
                    width: size.width.0 as u32,
                    height: size.height.0 as u32,
                    depth_or_array_layers: 1,
                },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
                view_formats: &[],
                texture_binding_view_dimension: None,
            });
            let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
            (texture, view, None)
        };

        let texture_list = &mut self.storage[kind];
        #[cfg(not(target_family = "wasm"))]
        let (index, generation) = if let Some((preferred_index, recycled_generation)) = reused_slot
        {
            let decision = select_recycled_slot_and_generation(
                &mut texture_list.free_list,
                preferred_index,
                recycled_generation,
                &mut self.next_texture_generation,
            );
            (decision.slot_index, decision.generation)
        } else {
            let index = texture_list.free_list.pop();
            let generation = self.next_texture_generation;
            self.next_texture_generation = self.next_texture_generation.wrapping_add(1);
            (index, generation)
        };
        #[cfg(target_family = "wasm")]
        let (index, generation) = {
            let index = texture_list.free_list.pop();
            let generation = self.next_texture_generation;
            self.next_texture_generation = self.next_texture_generation.wrapping_add(1);
            (index, generation)
        };

        let atlas_texture = WgpuAtlasTexture {
            id: AtlasTextureId {
                index: index.unwrap_or(texture_list.textures.len()) as u32,
                kind,
            },
            generation,
            dedicated,
            is_image,
            byte_size,
            allocator: AtlasAllocator::new(device_size_to_etagere(size)),
            format,
            texture,
            view,
            cached_bind_group,
            live_atlas_keys: 0,
        };

        if let Some(ix) = index {
            texture_list.textures[ix] = Some(atlas_texture);
            texture_list
                .textures
                .get_mut(ix)
                .and_then(|t| t.as_mut())
                .expect("texture must exist")
        } else {
            texture_list.textures.push(Some(atlas_texture));
            texture_list
                .textures
                .last_mut()
                .and_then(|t| t.as_mut())
                .expect("texture must exist")
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn drain_expired_recycled_dedicated(&mut self, now: Instant) -> Vec<RecycledDedicatedTexture> {
        let mut expired = Vec::new();
        let mut idx = 0;
        while idx < self.recycled_dedicated.len() {
            if now.duration_since(self.recycled_dedicated[idx].recycled_at)
                >= RECYCLED_DEDICATED_TTL
            {
                expired.push(self.recycled_dedicated.remove(idx));
            } else {
                idx += 1;
            }
        }
        if !expired.is_empty() {
            self.dropped_textures = true;
            self.dropped_texture_count = self
                .dropped_texture_count
                .wrapping_add(expired.len() as u64);
        }
        expired
    }

    #[cfg(not(target_family = "wasm"))]
    fn drain_expired_staging_buffers(&mut self, now: Instant) -> Vec<VideoStagingSlot<wgpu::Buffer>> {
        let expired = self
            .staging_pool
            .drain_expired(now, RECYCLED_DEDICATED_TTL);
        if !expired.is_empty() {
            self.dropped_textures = true;
            self.dropped_texture_count = self
                .dropped_texture_count
                .wrapping_add(expired.len() as u64);
        }
        expired
    }

    /// RATRIX PATCH (v0.4.14): zero-alloc 2-slot ping-pong `MAP_WRITE | COPY_SRC` staging path
    /// for dedicated video texture uploads (`width >= 1024 || height >= 1024`).
    ///
    /// Copies pixel rows into an already-mapped pooled staging buffer and records
    /// `copy_buffer_to_texture` into a command buffer that `WgpuAtlas::get_or_insert_with` submits
    /// and re-maps (`map_async`) outside the atlas mutex. Returns `false` if both slots are
    /// in-flight or limits prevent staging, letting the caller fall back to `queue.write_texture`.
    #[cfg(not(target_family = "wasm"))]
    fn try_stage_video_upload(
        &mut self,
        id: AtlasTextureId,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
    ) -> bool {
        let width = bounds.size.width.0 as u32;
        let height = bounds.size.height.0 as u32;
        let (format, bytes_per_pixel) = {
            let Some(texture) = self.storage.get(id) else {
                return false;
            };
            if !is_video_staging_upload(texture, width, height) {
                return false;
            }
            (texture.format, u32::from(texture.bytes_per_pixel()))
        };

        let Some(layout) = compute_staged_upload_layout(width, height, bytes_per_pixel) else {
            return false;
        };
        if layout.total_bytes > self.device.limits().max_buffer_size {
            return false;
        }
        let expected_src_bytes = (layout.unpadded_bytes_per_row as usize)
            .checked_mul(height as usize)
            .unwrap_or(usize::MAX);
        if bytes.len() < expected_src_bytes {
            return false;
        }

        if self.staging_pool.has_in_flight() {
            let _ = self.device.poll(wgpu::PollType::Poll);
        }

        let now = Instant::now();
        let device = &self.device;
        let outcome = self.staging_pool.acquire(layout.total_bytes, now, |size| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("atlas_video_staging"),
                size,
                usage: wgpu::BufferUsages::MAP_WRITE | wgpu::BufferUsages::COPY_SRC,
                mapped_at_creation: true,
            })
        });

        let (slot, evicted) = match outcome {
            AcquireStagingOutcome::Acquired { slot, evicted } => (slot, evicted),
            AcquireStagingOutcome::Busy { evicted } => {
                if !evicted.is_empty() {
                    self.dropped_textures = true;
                    self.dropped_texture_count = self
                        .dropped_texture_count
                        .wrapping_add(evicted.len() as u64);
                    self.pending_dropped_staging.extend(evicted);
                }
                return false;
            }
        };

        if !evicted.is_empty() {
            self.dropped_textures = true;
            self.dropped_texture_count = self
                .dropped_texture_count
                .wrapping_add(evicted.len() as u64);
            self.pending_dropped_staging.extend(evicted);
        }

        let swizzle = matches!(format, wgpu::TextureFormat::Rgba8Unorm);
        let copied = match slot.buffer.slice(..layout.total_bytes).get_mapped_range_mut() {
            Ok(mut mapped) => {
                let dst_len = mapped.len();
                let ok = write_pixels_to_staged_rows(
                    bytes,
                    dst_len,
                    layout,
                    swizzle,
                    |offset, chunk| {
                        mapped.slice(offset..offset + chunk.len()).copy_from_slice(chunk);
                    },
                );
                drop(mapped);
                slot.buffer.unmap();
                ok
            }
            Err(error) => {
                log::debug!("wgpu atlas staging map unavailable, falling back: {error}");
                false
            }
        };

        if !copied {
            self.dropped_textures = true;
            self.dropped_texture_count = self.dropped_texture_count.wrapping_add(1);
            self.pending_dropped_staging.push(slot);
            return false;
        }

        let Some(texture) = self.storage.get(id) else {
            self.dropped_textures = true;
            self.dropped_texture_count = self.dropped_texture_count.wrapping_add(1);
            self.pending_dropped_staging.push(slot);
            return false;
        };

        let mut encoder = self
            .device
            .create_command_encoder(&wgpu::CommandEncoderDescriptor {
                label: Some("atlas_video_staging_copy"),
            });
        encoder.copy_buffer_to_texture(
            wgpu::TexelCopyBufferInfo {
                buffer: &slot.buffer,
                layout: wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(layout.padded_bytes_per_row),
                    rows_per_image: Some(height),
                },
            },
            wgpu::TexelCopyTextureInfo {
                texture: &texture.texture,
                mip_level: 0,
                origin: wgpu::Origin3d {
                    x: bounds.origin.x.0 as u32,
                    y: bounds.origin.y.0 as u32,
                    z: 0,
                },
                aspect: wgpu::TextureAspect::All,
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        self.pending_staged_submits.push(PendingStagedSubmit {
            command_buffer: encoder.finish(),
            slot,
        });
        true
    }

    fn upload_texture(
        &mut self,
        id: AtlasTextureId,
        tile_id: TileId,
        bounds: Bounds<DevicePixels>,
        bytes: &[u8],
    ) {
        // RATRIX PATCH (v0.4.14): upload dedicated video-sized textures via the 2-slot ping-pong
        // staging pool to eliminate per-frame VkDeviceMemory alloc/map/page-fault/free churn.
        #[cfg(not(target_family = "wasm"))]
        if self.try_stage_video_upload(id, bounds, bytes) {
            return;
        }

        // RATRIX PATCH (P10): write dedicated textures directly so video frames skip the
        // per-frame `Vec<u8>` clone in `pending_uploads` (`Cow::Borrowed` on Bgra8Unorm).
        if let Some(texture) = self.storage.get(id)
            && texture.dedicated
        {
            let data = swizzle_upload_data(bytes, texture.format);
            let bytes_per_pixel = texture.bytes_per_pixel();
            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: bounds.origin.x.0 as u32,
                        y: bounds.origin.y.0 as u32,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(bounds.size.width.0 as u32 * bytes_per_pixel as u32),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: bounds.size.width.0 as u32,
                    height: bounds.size.height.0 as u32,
                    depth_or_array_layers: 1,
                },
            );
            return;
        }

        let data = self
            .storage
            .get(id)
            .map(|texture| swizzle_upload_data(bytes, texture.format).into_owned())
            .unwrap_or_else(|| bytes.to_vec());

        self.pending_uploads
            .insert((id, tile_id.0), PendingUpload { bounds, data });
    }

    fn flush_uploads(&mut self) {
        for ((id, _), upload) in self.pending_uploads.drain() {
            let Some(texture) = self.storage.get(id) else {
                continue;
            };
            let bytes_per_pixel = texture.bytes_per_pixel();

            self.queue.write_texture(
                wgpu::TexelCopyTextureInfo {
                    texture: &texture.texture,
                    mip_level: 0,
                    origin: wgpu::Origin3d {
                        x: upload.bounds.origin.x.0 as u32,
                        y: upload.bounds.origin.y.0 as u32,
                        z: 0,
                    },
                    aspect: wgpu::TextureAspect::All,
                },
                &upload.data,
                wgpu::TexelCopyBufferLayout {
                    offset: 0,
                    bytes_per_row: Some(upload.bounds.size.width.0 as u32 * bytes_per_pixel as u32),
                    rows_per_image: None,
                },
                wgpu::Extent3d {
                    width: upload.bounds.size.width.0 as u32,
                    height: upload.bounds.size.height.0 as u32,
                    depth_or_array_layers: 1,
                },
            );
        }
    }
}

#[derive(Default)]
struct WgpuAtlasStorage {
    monochrome_textures: AtlasTextureList<WgpuAtlasTexture>,
    subpixel_textures: AtlasTextureList<WgpuAtlasTexture>,
    polychrome_textures: AtlasTextureList<WgpuAtlasTexture>,
}

impl ops::Index<AtlasTextureKind> for WgpuAtlasStorage {
    type Output = AtlasTextureList<WgpuAtlasTexture>;
    fn index(&self, kind: AtlasTextureKind) -> &Self::Output {
        match kind {
            AtlasTextureKind::Monochrome => &self.monochrome_textures,
            AtlasTextureKind::Subpixel => &self.subpixel_textures,
            AtlasTextureKind::Polychrome => &self.polychrome_textures,
        }
    }
}

impl ops::IndexMut<AtlasTextureKind> for WgpuAtlasStorage {
    fn index_mut(&mut self, kind: AtlasTextureKind) -> &mut Self::Output {
        match kind {
            AtlasTextureKind::Monochrome => &mut self.monochrome_textures,
            AtlasTextureKind::Subpixel => &mut self.subpixel_textures,
            AtlasTextureKind::Polychrome => &mut self.polychrome_textures,
        }
    }
}

impl WgpuAtlasStorage {
    fn get(&self, id: AtlasTextureId) -> Option<&WgpuAtlasTexture> {
        self[id.kind]
            .textures
            .get(id.index as usize)
            .and_then(|t| t.as_ref())
    }

    fn get_mut(&mut self, id: AtlasTextureId) -> Option<&mut WgpuAtlasTexture> {
        self[id.kind]
            .textures
            .get_mut(id.index as usize)
            .and_then(|t| t.as_mut())
    }

    fn has_live_textures(&self) -> bool {
        self.monochrome_textures
            .textures
            .iter()
            .any(Option::is_some)
            || self.subpixel_textures.textures.iter().any(Option::is_some)
            || self
                .polychrome_textures
                .textures
                .iter()
                .any(Option::is_some)
    }
}

struct WgpuAtlasTexture {
    id: AtlasTextureId,
    generation: u64,
    dedicated: bool,
    is_image: bool,
    byte_size: usize,
    allocator: AtlasAllocator,
    texture: wgpu::Texture,
    view: wgpu::TextureView,
    cached_bind_group: Option<wgpu::BindGroup>,
    format: wgpu::TextureFormat,
    live_atlas_keys: u32,
}

impl WgpuAtlasTexture {
    fn allocate(&mut self, size: Size<DevicePixels>) -> Option<AtlasTile> {
        if !self.dedicated && self.live_atlas_keys >= MAX_PACKED_TILES_PER_TEXTURE {
            return None;
        }
        let allocation = self.allocator.allocate(device_size_to_etagere(size))?;
        let tile = AtlasTile {
            texture_id: self.id,
            tile_id: allocation.id.into(),
            padding: 0,
            bounds: Bounds {
                origin: etagere_point_to_device(allocation.rectangle.min),
                size,
            },
        };
        self.live_atlas_keys += 1;
        Some(tile)
    }

    fn bytes_per_pixel(&self) -> u8 {
        match self.format {
            wgpu::TextureFormat::R8Unorm => 1,
            wgpu::TextureFormat::Bgra8Unorm | wgpu::TextureFormat::Rgba8Unorm => 4,
            _ => 4,
        }
    }

    fn decrement_ref_count(&mut self) {
        self.live_atlas_keys -= 1;
    }

    fn is_unreferenced(&self) -> bool {
        self.live_atlas_keys == 0
    }
}

fn swizzle_upload_data<'a>(bytes: &'a [u8], format: wgpu::TextureFormat) -> Cow<'a, [u8]> {
    match format {
        wgpu::TextureFormat::Rgba8Unorm => {
            let mut data = bytes.to_vec();
            for pixel in data.chunks_exact_mut(4) {
                pixel.swap(0, 2);
            }
            Cow::Owned(data)
        }
        _ => Cow::Borrowed(bytes),
    }
}

#[cfg(all(test, not(target_family = "wasm")))]
mod tests {
    use super::*;
    use gpui::block_on;
    use gpui::{ImageId, RenderImageParams};
    use std::sync::Arc;

    fn test_device_and_queue() -> anyhow::Result<(Arc<wgpu::Device>, Arc<wgpu::Queue>)> {
        block_on(async {
            let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
                backends: wgpu::Backends::all(),
                flags: wgpu::InstanceFlags::default(),
                backend_options: wgpu::BackendOptions::default(),
                memory_budget_thresholds: wgpu::MemoryBudgetThresholds::default(),
                display: None,
            });
            let adapter = instance
                .request_adapter(&wgpu::RequestAdapterOptions {
                    power_preference: wgpu::PowerPreference::LowPower,
                    compatible_surface: None,
                    force_fallback_adapter: false,
                    apply_limit_buckets: false,
                })
                .await
                .map_err(|error| anyhow::anyhow!("failed to request adapter: {error}"))?;
            let (device, queue) = adapter
                .request_device(&wgpu::DeviceDescriptor {
                    label: Some("wgpu_atlas_test_device"),
                    required_features: wgpu::Features::empty(),
                    required_limits: wgpu::Limits::downlevel_defaults()
                        .using_resolution(adapter.limits())
                        .using_alignment(adapter.limits()),
                    memory_hints: wgpu::MemoryHints::MemoryUsage,
                    trace: wgpu::Trace::Off,
                    experimental_features: wgpu::ExperimentalFeatures::disabled(),
                    default_queue: wgpu::QueueDescriptor::default(),
                })
                .await
                .map_err(|error| anyhow::anyhow!("failed to request device: {error}"))?;
            Ok((Arc::new(device), Arc::new(queue)))
        })
    }

    #[test]
    fn before_frame_skips_uploads_for_removed_texture() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;

        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
        let key = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(1),
            frame_index: 0,
        });
        let size = Size {
            width: DevicePixels(1),
            height: DevicePixels(1),
        };
        let mut build = || Ok(Some((size, Cow::Owned(vec![0, 0, 0, 255]))));

        // Regression test: before the fix, this panicked in flush_uploads
        atlas
            .get_or_insert_with(key.clone(), &mut build)?
            .expect("tile should be created");
        atlas.remove(&key);
        atlas.before_frame();
        Ok(())
    }

    #[test]
    fn remove_deallocates_tile_space_for_reuse() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);

        let small = Size {
            width: DevicePixels(64),
            height: DevicePixels(64),
        };
        let medium = Size {
            width: DevicePixels(500),
            height: DevicePixels(500),
        };

        let make_key = |image_id: usize| {
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(image_id),
                frame_index: 0,
            })
        };
        let insert = |key: AtlasKey, size: Size<DevicePixels>| {
            let byte_count = (size.width.0 as usize) * (size.height.0 as usize) * 4;
            atlas
                .get_or_insert_with(key, &mut || {
                    Ok(Some((size, Cow::Owned(vec![0u8; byte_count]))))
                })
                .expect("allocation should succeed")
                .expect("callback returns Some")
        };

        let keeper_key = make_key(1);
        let medium_key_a = make_key(2);
        let medium_key_b = make_key(3);
        let medium_key_c = make_key(4);

        let keeper_tile = insert(keeper_key, small);
        let tile_a = insert(medium_key_a.clone(), medium);
        let tile_b = insert(medium_key_b, medium);
        assert_eq!(keeper_tile.texture_id, tile_a.texture_id);
        assert_eq!(keeper_tile.texture_id, tile_b.texture_id);

        atlas.remove(&medium_key_a);
        let tile_c = insert(medium_key_c, medium);
        assert_eq!(tile_c.texture_id, keeper_tile.texture_id);
        Ok(())
    }

    #[test]
    fn reused_texture_id_has_new_generation() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
        let size = Size {
            width: DevicePixels(700),
            height: DevicePixels(700),
        };
        let make_key = |image_id| {
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(image_id),
                frame_index: 0,
            })
        };
        let insert = |key: AtlasKey| {
            atlas
                .get_or_insert_with(key, &mut || {
                    Ok(Some((
                        size,
                        Cow::Owned(vec![0; size.width.0 as usize * size.height.0 as usize * 4]),
                    )))
                })
                .expect("allocation should succeed")
                .expect("callback returns Some")
        };

        let first_key = make_key(1);
        let first_tile = insert(first_key.clone());
        let first_generation = atlas
            .get_texture_info(first_tile.texture_id)
            .context("first texture should exist")?
            .generation;
        atlas.remove(&first_key);
        assert!(atlas.get_texture_info(first_tile.texture_id).is_none());

        let second_tile = insert(make_key(2));
        let second_generation = atlas
            .get_texture_info(second_tile.texture_id)
            .context("second texture should exist")?
            .generation;

        assert_eq!(second_tile.texture_id, first_tile.texture_id);
        assert_ne!(second_generation, first_generation);
        Ok(())
    }

    #[test]
    fn swizzle_upload_data_preserves_bgra_uploads() {
        let input = vec![0x10, 0x20, 0x30, 0x40];
        assert_eq!(
            swizzle_upload_data(&input, wgpu::TextureFormat::Bgra8Unorm).as_ref(),
            input.as_slice()
        );
    }

    #[test]
    fn swizzle_upload_data_converts_bgra_to_rgba() {
        let input = vec![0x10, 0x20, 0x30, 0x40, 0xAA, 0xBB, 0xCC, 0xDD];
        assert_eq!(
            swizzle_upload_data(&input, wgpu::TextureFormat::Rgba8Unorm).as_ref(),
            &[0x30, 0x20, 0x10, 0x40, 0xCC, 0xBB, 0xAA, 0xDD]
        );
    }

    #[test]
    fn oversized_tiles_use_dedicated_exact_size_textures() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);

        let wide = Size {
            width: DevicePixels(1400),
            height: DevicePixels(300),
        };
        let small = Size {
            width: DevicePixels(32),
            height: DevicePixels(32),
        };

        let wide_key = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(1),
            frame_index: 0,
        });
        let small_key = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(2),
            frame_index: 0,
        });

        let wide_tile = atlas
            .get_or_insert_with(wide_key.clone(), &mut || {
                Ok(Some((wide, Cow::Owned(vec![0u8; 1400 * 300 * 4]))))
            })?
            .context("wide tile should be allocated")?;
        let small_tile = atlas
            .get_or_insert_with(small_key, &mut || {
                Ok(Some((small, Cow::Owned(vec![0u8; 32 * 32 * 4]))))
            })?
            .context("small tile should be allocated")?;

        assert_ne!(wide_tile.texture_id, small_tile.texture_id);
        {
            let lock = atlas.state.lock();
            let wide_texture = lock
                .backend
                .storage
                .get(wide_tile.texture_id)
                .context("wide texture should exist")?;
            assert_eq!(wide_texture.texture.width(), 1400);
            assert_eq!(wide_texture.texture.height(), 300);
        }

        assert!(!atlas.take_dropped_textures());
        atlas.remove(&wide_key);
        assert!(atlas.get_texture_info(wide_tile.texture_id).is_none());
        assert!(atlas.get_texture_info(small_tile.texture_id).is_some());
        assert!(atlas.take_dropped_textures());
        assert!(!atlas.take_dropped_textures());
        Ok(())
    }

    #[test]
    fn transient_and_small_keeper_cycles_do_not_fragment_pages() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);

        let make_key = |image_id: usize| {
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(image_id),
                frame_index: 0,
            })
        };
        let insert = |key: AtlasKey, size: Size<DevicePixels>| {
            let byte_count = (size.width.0 as usize) * (size.height.0 as usize) * 4;
            atlas
                .get_or_insert_with(key, &mut || {
                    Ok(Some((size, Cow::Owned(vec![0u8; byte_count]))))
                })
                .expect("allocation should succeed")
                .expect("callback returns Some")
        };

        for (base_id, transient_side) in [(0usize, 1000i32), (100usize, 500i32)] {
            let transient_size = Size {
                width: DevicePixels(transient_side),
                height: DevicePixels(transient_side),
            };
            let keeper_size = Size {
                width: DevicePixels(8),
                height: DevicePixels(8),
            };
            for step in 0..17 {
                let transient_key = make_key(base_id + step * 2);
                let keeper_key = make_key(base_id + step * 2 + 1);
                insert(transient_key.clone(), transient_size);
                insert(keeper_key, keeper_size);
                atlas.remove(&transient_key);
            }
        }

        let live_polychrome_textures = atlas
            .state
            .lock()
            .backend
            .storage
            .polychrome_textures
            .textures
            .iter()
            .filter(|slot| slot.is_some())
            .count();
        assert_eq!(live_polychrome_textures, 1);
        Ok(())
    }

    #[test]
    fn remove_cancels_pending_upload_on_shared_packed_texture() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);

        let keeper_key = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(1),
            frame_index: 0,
        });
        let transient_key = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(2),
            frame_index: 0,
        });
        let small = Size {
            width: DevicePixels(32),
            height: DevicePixels(32),
        };

        let keeper_tile = atlas
            .get_or_insert_with(keeper_key, &mut || {
                Ok(Some((small, Cow::Owned(vec![0u8; 32 * 32 * 4]))))
            })?
            .context("keeper tile should be allocated")?;
        let transient_tile = atlas
            .get_or_insert_with(transient_key.clone(), &mut || {
                Ok(Some((small, Cow::Owned(vec![1u8; 32 * 32 * 4]))))
            })?
            .context("transient tile should be allocated")?;
        assert_eq!(keeper_tile.texture_id, transient_tile.texture_id);

        atlas.remove(&transient_key);
        let pending_uploads = &atlas.state.lock().backend.pending_uploads;
        assert_eq!(pending_uploads.len(), 1);
        assert!(pending_uploads.contains_key(&(keeper_tile.texture_id, keeper_tile.tile_id.0)));
        Ok(())
    }

    #[test]
    fn tiny_tile_churn_does_not_overlap_live_tile() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);

        let total = 65_535usize;
        let tiny = Size {
            width: DevicePixels(1),
            height: DevicePixels(1),
        };
        let mut tiles = Vec::with_capacity(total);
        for index in 0..total {
            let key = AtlasKey::Image(RenderImageParams {
                image_id: ImageId(index + 1),
                frame_index: 0,
            });
            let tile = atlas
                .get_or_insert_with(key, &mut || {
                    Ok(Some((tiny, Cow::Borrowed(&[0u8, 0, 0, 255]))))
                })?
                .context("tiny tile should be allocated")?;
            tiles.push(tile);
        }

        let keeper_tile = *tiles.last().context("keeper tile should exist")?;
        for index in 0..(total - 1) {
            atlas.remove(&AtlasKey::Image(RenderImageParams {
                image_id: ImageId(index + 1),
                frame_index: 0,
            }));
        }

        let replacement = atlas
            .get_or_insert_with(
                AtlasKey::Image(RenderImageParams {
                    image_id: ImageId(total + 1),
                    frame_index: 0,
                }),
                &mut || Ok(Some((tiny, Cow::Borrowed(&[255u8, 0, 0, 255])))),
            )?
            .context("replacement tile should be allocated")?;

        if replacement.texture_id == keeper_tile.texture_id {
            assert_ne!(replacement.bounds.origin, keeper_tile.bounds.origin);
        }

        let mono_size = Size {
            width: DevicePixels(1),
            height: DevicePixels(8),
        };
        let mono_bytes = [255u8; 8];
        let mut mono_tiles = Vec::with_capacity(total);
        for index in 0..total {
            let key = AtlasKey::Svg(gpui::RenderSvgParams {
                path: gpui::SharedString::from(format!("g{index}")),
                size: mono_size,
            });
            let tile = atlas
                .get_or_insert_with(key, &mut || {
                    Ok(Some((mono_size, Cow::Borrowed(&mono_bytes))))
                })?
                .context("monochrome tile should be allocated")?;
            mono_tiles.push(tile);
        }

        let mono_keeper = *mono_tiles.last().context("mono keeper should exist")?;
        for index in 0..(total - 1) {
            atlas.remove(&AtlasKey::Svg(gpui::RenderSvgParams {
                path: gpui::SharedString::from(format!("g{index}")),
                size: mono_size,
            }));
        }

        let mono_replacement = atlas
            .get_or_insert_with(
                AtlasKey::Svg(gpui::RenderSvgParams {
                    path: gpui::SharedString::from("g_replacement"),
                    size: mono_size,
                }),
                &mut || Ok(Some((mono_size, Cow::Borrowed(&mono_bytes)))),
            )?
            .context("monochrome replacement should be allocated")?;

        if mono_replacement.texture_id == mono_keeper.texture_id {
            assert_ne!(mono_replacement.bounds.origin, mono_keeper.bounds.origin);
        }
        Ok(())
    }

    #[test]
    fn clear_reports_glyphs_invalidated_once() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);

        assert!(!atlas.take_glyphs_invalidated());
        atlas.clear();
        assert!(atlas.take_glyphs_invalidated());
        assert!(!atlas.take_glyphs_invalidated());
        Ok(())
    }

    #[test]
    fn video_sized_dedicated_textures_reuse_pool_preserves_generation() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
        let size = Size {
            width: DevicePixels(1024),
            height: DevicePixels(1024),
        };
        let bytes = vec![0x22u8; 1024 * 1024 * 4];
        let make_key = |id| {
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(id),
                frame_index: 0,
            })
        };

        let first = atlas
            .get_or_insert_with(make_key(1), &mut || {
                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
            })?
            .context("first video tile")?;
        let first_gen = atlas
            .get_texture_info(first.texture_id)
            .context("first info")?
            .generation;
        // Dedicated video upload goes directly to queue.write_texture, skipping pending_uploads.
        assert!(atlas.state.lock().backend.pending_uploads.is_empty());

        atlas.remove(&make_key(1));
        assert!(atlas.get_texture_info(first.texture_id).is_none());
        assert!(!atlas.take_dropped_textures());
        assert_eq!(atlas.state.lock().backend.recycled_dedicated.len(), 1);

        let second = atlas
            .get_or_insert_with(make_key(2), &mut || {
                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
            })?
            .context("second video tile")?;
        let second_gen = atlas
            .get_texture_info(second.texture_id)
            .context("second info")?
            .generation;

        assert_eq!(second.texture_id, first.texture_id);
        assert_eq!(second_gen, first_gen);
        assert_eq!(atlas.state.lock().backend.recycled_hits, 1);
        assert!(atlas.state.lock().backend.recycled_dedicated.is_empty());
        assert!(atlas.state.lock().backend.pending_uploads.is_empty());

        // Explicit purge releases recycled video textures immediately without waiting for TTL.
        atlas.remove(&make_key(2));
        assert_eq!(atlas.state.lock().backend.recycled_dedicated.len(), 1);
        assert_eq!(atlas.purge_recycled_dedicated(), 1);
        assert!(atlas.state.lock().backend.recycled_dedicated.is_empty());
        assert!(atlas.take_dropped_textures());
        Ok(())
    }

    #[test]
    fn video_texture_pool_caps_at_two_and_evicts_oldest() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
        let make_key = |id| {
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(id),
                frame_index: 0,
            })
        };
        let insert_and_remove = |id: usize, w: i32, h: i32| -> anyhow::Result<()> {
            let size = Size {
                width: DevicePixels(w),
                height: DevicePixels(h),
            };
            let bytes = vec![0u8; (w as usize) * (h as usize) * 4];
            let key = make_key(id);
            atlas
                .get_or_insert_with(key.clone(), &mut || {
                    Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
                })?
                .context("tile allocated")?;
            atlas.remove(&key);
            Ok(())
        };

        insert_and_remove(1, 1024, 1024)?;
        insert_and_remove(2, 1280, 1024)?;
        assert!(!atlas.take_dropped_textures());
        assert_eq!(atlas.state.lock().backend.recycled_dedicated.len(), 2);

        // Third distinct resolution evicts the oldest (1024x1024) and marks dropped_textures.
        insert_and_remove(3, 1920, 1080)?;
        assert!(atlas.take_dropped_textures());
        let lock = atlas.state.lock();
        assert_eq!(
            lock.backend.recycled_dedicated.len(),
            RECYCLED_DEDICATED_CAP
        );
        assert_eq!(lock.backend.recycled_dedicated[0].width, 1280);
        assert_eq!(lock.backend.recycled_dedicated[1].width, 1920);
        Ok(())
    }

    #[test]
    fn video_texture_pool_drops_on_ttl_sweep_and_clear() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
        let size = Size {
            width: DevicePixels(1024),
            height: DevicePixels(1024),
        };
        let bytes = vec![0u8; 1024 * 1024 * 4];
        let key1 = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(1),
            frame_index: 0,
        });
        let key2 = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(2),
            frame_index: 0,
        });

        // 1. Expired entries are reclaimed by drain_expired_recycled_dedicated / before_frame.
        atlas
            .get_or_insert_with(key1.clone(), &mut || {
                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
            })?
            .context("tile 1")?;
        atlas.remove(&key1);
        assert!(!atlas.take_dropped_textures());
        {
            let mut lock = atlas.state.lock();
            lock.backend.recycled_dedicated[0].recycled_at =
                Instant::now() - RECYCLED_DEDICATED_TTL - Duration::from_millis(10);
        }
        atlas.before_frame();
        assert!(atlas.state.lock().backend.recycled_dedicated.is_empty());
        assert!(atlas.take_dropped_textures());

        // 2. clear() drops non-expired recycled entries immediately and marks dropped_textures.
        atlas
            .get_or_insert_with(key2.clone(), &mut || {
                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
            })?
            .context("tile 2")?;
        atlas.remove(&key2);
        assert_eq!(atlas.state.lock().backend.recycled_dedicated.len(), 1);
        assert!(!atlas.take_dropped_textures());
        atlas.clear();
        assert!(atlas.state.lock().backend.recycled_dedicated.is_empty());
        assert!(atlas.take_dropped_textures());
        Ok(())
    }

    #[test]
    fn steady_state_60hz_alternating_video_swaps_zero_texture_reallocs_and_gen_bumps()
    -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let make_key = |id: usize| {
            AtlasKey::Image(RenderImageParams {
                image_id: ImageId(id),
                frame_index: 0,
            })
        };

        // Exercise both 1920x1080 (remote 1080p share) and 1024x1024 (padded local preview).
        for &(w, h) in &[(1920i32, 1080i32), (1024i32, 1024i32)] {
            let atlas = WgpuAtlas::new(
                Arc::clone(&device),
                Arc::clone(&queue),
                wgpu::TextureFormat::Bgra8Unorm,
            );
            let size = Size {
                width: DevicePixels(w),
                height: DevicePixels(h),
            };
            let bytes = vec![0u8; (w as usize) * (h as usize) * 4];

            // Double-buffered warmup: frame 1 and frame 2 overlap during paint before frame 1
            // is evicted at finish_frame().
            let tile1 = atlas
                .get_or_insert_with(make_key(1), &mut || {
                    Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
                })?
                .context("warmup tile 1")?;
            let gen1 = atlas
                .get_texture_info(tile1.texture_id)
                .context("warmup info 1")?
                .generation;

            let tile2 = atlas
                .get_or_insert_with(make_key(2), &mut || {
                    Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
                })?
                .context("warmup tile 2")?;
            let gen2 = atlas
                .get_texture_info(tile2.texture_id)
                .context("warmup info 2")?
                .generation;
            assert_ne!(tile1.texture_id, tile2.texture_id);
            atlas.remove(&make_key(1));

            let warmup_next_gen = atlas.state.lock().backend.next_texture_generation;
            let warmup_dropped = atlas.state.lock().backend.dropped_texture_count;
            let warmup_hits = atlas.state.lock().backend.recycled_hits;
            assert_eq!(warmup_hits, 0);

            // 60 steady-state alternating frames (1 s at 60 Hz): 100% recycled slot hits,
            // 0 texture reallocations, and 0 texture_generation bumps.
            let steady_frames = 60usize;
            for frame_id in 3..(3 + steady_frames) {
                let tile = atlas
                    .get_or_insert_with(make_key(frame_id), &mut || {
                        Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
                    })?
                    .context("steady-state video tile")?;
                let info = atlas
                    .get_texture_info(tile.texture_id)
                    .context("steady-state info")?;
                if frame_id % 2 == 1 {
                    assert_eq!(tile.texture_id, tile1.texture_id);
                    assert_eq!(info.generation, gen1);
                } else {
                    assert_eq!(tile.texture_id, tile2.texture_id);
                    assert_eq!(info.generation, gen2);
                }
                atlas.remove(&make_key(frame_id - 1));
            }

            let lock = atlas.state.lock();
            assert_eq!(
                lock.backend.recycled_hits - warmup_hits,
                steady_frames as u64,
                "expected 100% recycled hit rate for {w}x{h}"
            );
            assert_eq!(
                lock.backend.next_texture_generation, warmup_next_gen,
                "expected 0 texture_generation bumps in steady state for {w}x{h}"
            );
            assert_eq!(
                lock.backend.dropped_texture_count, warmup_dropped,
                "expected 0 texture drops/reallocations in steady state for {w}x{h}"
            );
            assert!(
                lock.backend.staging_pool.len() <= 2,
                "staging pool must remain bounded to 2 slots for {w}x{h}"
            );
            assert!(
                lock.backend.staging_pool.allocations() <= 2,
                "expected at most 2 staging buffer allocations across 60 Hz frames for {w}x{h}, got {}",
                lock.backend.staging_pool.allocations()
            );
        }
        Ok(())
    }

    #[test]
    fn video_staging_pool_evicts_after_ttl_and_clears_immediately_on_purge() -> anyhow::Result<()> {
        let (device, queue) = test_device_and_queue()?;
        let atlas = WgpuAtlas::new(device, queue, wgpu::TextureFormat::Bgra8Unorm);
        let size = Size {
            width: DevicePixels(1024),
            height: DevicePixels(1024),
        };
        let bytes = vec![0x33u8; 1024 * 1024 * 4];
        let key1 = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(1),
            frame_index: 0,
        });
        let key2 = AtlasKey::Image(RenderImageParams {
            image_id: ImageId(2),
            frame_index: 0,
        });

        atlas
            .get_or_insert_with(key1.clone(), &mut || {
                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
            })?
            .context("tile 1")?;
        assert_eq!(atlas.state.lock().backend.staging_pool.len(), 1);
        assert_eq!(atlas.state.lock().backend.staging_pool.allocations(), 1);

        // Expire the staging buffer past RECYCLED_DEDICATED_TTL (350 ms) and drain in before_frame.
        {
            let mut lock = atlas.state.lock();
            for slot in lock.backend.staging_pool.slots_mut() {
                slot.last_used_at =
                    Instant::now() - RECYCLED_DEDICATED_TTL - Duration::from_millis(10);
            }
        }
        atlas.before_frame();
        assert!(atlas.state.lock().backend.staging_pool.is_empty());
        assert!(atlas.take_dropped_textures());

        // Re-upload and verify purge_recycled_dedicated() releases staging buffers immediately.
        atlas
            .get_or_insert_with(key2.clone(), &mut || {
                Ok(Some((size, Cow::Borrowed(bytes.as_slice()))))
            })?
            .context("tile 2")?;
        atlas.remove(&key1);
        atlas.remove(&key2);
        assert!(!atlas.state.lock().backend.staging_pool.is_empty());
        let _ = atlas.purge_recycled_dedicated();
        assert!(atlas.state.lock().backend.staging_pool.is_empty());
        assert!(atlas.state.lock().backend.recycled_dedicated.is_empty());
        assert!(atlas.take_dropped_textures());
        Ok(())
    }
}
