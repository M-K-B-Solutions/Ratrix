//! RATRIX PATCH (v0.4.1): deterministic stop + join controller for `WgpuAtlas` background threads.
//!
//! Upstream `WgpuAtlas::schedule_reclaim_poll_with` spawns a detached `wgpu-atlas-reclaim` thread
//! (truncated to `wgpu-atlas-recl` on Linux) and `WgpuAtlas::drop` only flips `stopped = true`
//! without waking its sleep or joining it. Ratrix's P10 `wgpu-atlas-recycle-sweep` thread had the
//! same detached-thread shutdown hazard. On exit, a sleeping or in-flight `device.poll(...)` call
//! can race with dynamic library teardown (`_dl_fini` / `munmap` of `libnvidia-glcore.so`) and
//! segfault.
//!
//! This module centralizes state, interruptible waiting (`Condvar`), and `JoinHandle` ownership
//! for both worker threads per `WgpuContext` generation:
//! - Strict lock discipline: callers never hold `WgpuAtlas::state` while joining. Spawning
//!   happens under this module's mutex while `stopped` is checked so `request_stop()` /
//!   `stop_and_join()` can never miss a racing spawn, and `JoinHandle::join()` always runs outside
//!   every lock.
//! - Dependency-free (`std` only) on purpose: `tests/gpui_vendor_patches.rs` in the Ratrix
//!   workspace compiles this exact file to run its unit tests without a GPU.

use std::{
    io,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, MutexGuard,
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

/// Outcome of calling [`ReclaimController::stop_and_join`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct StopReport {
    pub(crate) joined: usize,
    pub(crate) panicked: usize,
}

/// Decision returned to the `wgpu-atlas-reclaim` loop after a non-empty `device.poll`.
pub(crate) enum ReclaimStep {
    Stop,
    NewTarget(Arc<AtomicBool>),
    Continue,
}

/// Returned when a caller submits a new completion token to `ReclaimController`.
pub(crate) enum ScheduleOutcome {
    /// Controller is already stopped or a reclaim worker is already running.
    NoSpawn,
    /// Caller must now run the newly spawned thread (already tracked by the controller),
    /// after joining any previously finished handles returned here.
    Spawned { finished: Vec<JoinHandle<()>> },
}

/// Returned when a caller attempts to start the recycle sweep thread.
pub(crate) enum SweepOutcome {
    /// Controller is already stopped or a sweep worker is already running.
    NoSpawn,
    /// Sweep worker spawned and tracked; caller should join any previously finished handles.
    Spawned { finished: Vec<JoinHandle<()>> },
}

#[derive(Default)]
struct ReclaimInner {
    stopped: bool,
    reclaim_running: bool,
    sweep_running: bool,
    pending: Option<Arc<AtomicBool>>,
    reclaim_handle: Option<JoinHandle<()>>,
    sweep_handle: Option<JoinHandle<()>>,
    retired: Vec<JoinHandle<()>>,
}

/// Coordinates the single-flight `wgpu-atlas-reclaim` and `wgpu-atlas-recycle-sweep` threads.
#[derive(Default)]
pub(crate) struct ReclaimController {
    inner: Mutex<ReclaimInner>,
    cvar: Condvar,
}

/// RAII guard resetting `reclaim_running = false` when the reclaim worker exits or unwinds.
pub(crate) struct ReclaimExitGuard<'a> {
    controller: &'a ReclaimController,
}

impl Drop for ReclaimExitGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.controller.lock();
        inner.reclaim_running = false;
    }
}

/// RAII guard resetting `sweep_running = false` when the recycle sweep worker exits or unwinds.
pub(crate) struct SweepExitGuard<'a> {
    controller: &'a ReclaimController,
}

impl Drop for SweepExitGuard<'_> {
    fn drop(&mut self) {
        let mut inner = self.controller.lock();
        inner.sweep_running = false;
    }
}

impl ReclaimController {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, ReclaimInner> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.lock().stopped
    }

    /// Marks the controller stopped, drops any queued completion token, and wakes all waiters.
    pub(crate) fn request_stop(&self) {
        let mut inner = self.lock();
        inner.stopped = true;
        inner.pending = None;
        self.cvar.notify_all();
    }

    /// Stops all future spawns, wakes sleeping workers immediately, and joins every worker
    /// thread owned by this controller outside the mutex.
    pub(crate) fn stop_and_join(&self) -> StopReport {
        let handles = {
            let mut inner = self.lock();
            inner.stopped = true;
            inner.pending = None;
            self.cvar.notify_all();

            // Join sweep first because sweep can trigger reclaim scheduling (already blocked
            // by `stopped = true` above).
            let mut handles = Vec::with_capacity(2 + inner.retired.len());
            if let Some(sweep) = inner.sweep_handle.take() {
                handles.push(sweep);
            }
            if let Some(reclaim) = inner.reclaim_handle.take() {
                handles.push(reclaim);
            }
            handles.append(&mut inner.retired);
            handles
        };

        let mut report = StopReport::default();
        for handle in handles {
            match handle.join() {
                Ok(()) => report.joined += 1,
                Err(_) => {
                    report.joined += 1;
                    report.panicked += 1;
                }
            }
        }
        report
    }

    /// Waits up to `dur` unless [`Self::request_stop`] is called.
    ///
    /// Returns `true` if the timeout elapsed while still running, or `false` if stopped.
    pub(crate) fn wait_timeout(&self, dur: Duration) -> bool {
        let deadline = Instant::now() + dur;
        let mut inner = self.lock();
        while !inner.stopped {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return true;
            };
            if remaining.is_zero() {
                return true;
            }
            let (guard, wait_result) = self
                .cvar
                .wait_timeout(inner, remaining)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner = guard;
            if wait_result.timed_out() {
                return !inner.stopped;
            }
        }
        false
    }

    /// Records `done` and, if not stopped and no reclaim worker is currently running, spawns
    /// the named worker thread while holding the state lock so `stop_and_join()` cannot miss it.
    pub(crate) fn schedule_reclaim<F>(
        &self,
        thread_name: &str,
        done: Arc<AtomicBool>,
        worker_fn: F,
    ) -> io::Result<ScheduleOutcome>
    where
        F: FnOnce() + Send + 'static,
    {
        let mut inner = self.lock();
        if inner.stopped {
            return Ok(ScheduleOutcome::NoSpawn);
        }
        inner.pending = Some(done);
        if inner.reclaim_running {
            return Ok(ScheduleOutcome::NoSpawn);
        }
        inner.reclaim_running = true;

        match thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(worker_fn)
        {
            Ok(handle) => {
                if let Some(old) = inner.reclaim_handle.replace(handle) {
                    inner.retired.push(old);
                }
                let finished = take_finished(&mut inner.retired);
                Ok(ScheduleOutcome::Spawned { finished })
            }
            Err(error) => {
                inner.reclaim_running = false;
                Err(error)
            }
        }
    }

    /// If not stopped and no recycle sweep worker is running, spawns the named worker thread
    /// while holding the state lock so `stop_and_join()` cannot miss it.
    pub(crate) fn spawn_sweep<F>(&self, thread_name: &str, worker_fn: F) -> io::Result<SweepOutcome>
    where
        F: FnOnce() + Send + 'static,
    {
        let mut inner = self.lock();
        if inner.stopped || inner.sweep_running {
            return Ok(SweepOutcome::NoSpawn);
        }
        inner.sweep_running = true;

        match thread::Builder::new()
            .name(thread_name.to_owned())
            .spawn(worker_fn)
        {
            Ok(handle) => {
                if let Some(old) = inner.sweep_handle.replace(handle) {
                    inner.retired.push(old);
                }
                let finished = take_finished(&mut inner.retired);
                Ok(SweepOutcome::Spawned { finished })
            }
            Err(error) => {
                inner.sweep_running = false;
                Err(error)
            }
        }
    }

    /// Returns an exit guard for a spawned reclaim worker.
    pub(crate) fn reclaim_exit_guard(&self) -> ReclaimExitGuard<'_> {
        ReclaimExitGuard { controller: self }
    }

    /// Returns an exit guard for a spawned recycle sweep worker.
    pub(crate) fn sweep_exit_guard(&self) -> SweepExitGuard<'_> {
        SweepExitGuard { controller: self }
    }

    /// Pops the next queued completion token, or clears `reclaim_running` if stopped or empty.
    pub(crate) fn take_next_pending(&self) -> Option<Arc<AtomicBool>> {
        let mut inner = self.lock();
        if inner.stopped {
            inner.reclaim_running = false;
            return None;
        }
        let next = inner.pending.take();
        if next.is_none() {
            inner.reclaim_running = false;
        }
        next
    }

    /// Checks whether the reclaim worker should stop, switch to a newer token, or back off.
    pub(crate) fn next_step_after_poll(&self) -> ReclaimStep {
        let mut inner = self.lock();
        if inner.stopped {
            inner.reclaim_running = false;
            return ReclaimStep::Stop;
        }
        match inner.pending.take() {
            Some(newer) => ReclaimStep::NewTarget(newer),
            None => ReclaimStep::Continue,
        }
    }

    /// Marks the recycle sweep worker stopped when the recycled pool is empty.
    pub(crate) fn clear_sweep_running(&self) {
        self.lock().sweep_running = false;
    }

    /// Joins handles previously detached after natural completion, outside the mutex.
    pub(crate) fn join_finished(handles: Vec<JoinHandle<()>>) {
        for handle in handles {
            let _ = handle.join();
        }
    }

    /// Returns whether a newer completion token should keep the worker running, only for testing
    /// or diagnostics.
    #[cfg(test)]
    fn active_handle_count(&self) -> usize {
        let inner = self.lock();
        usize::from(inner.reclaim_handle.is_some())
            + usize::from(inner.sweep_handle.is_some())
            + inner.retired.len()
    }
}

fn take_finished(retired: &mut Vec<JoinHandle<()>>) -> Vec<JoinHandle<()>> {
    let mut finished = Vec::new();
    let mut idx = 0;
    while idx < retired.len() {
        if retired[idx].is_finished() {
            finished.push(retired.swap_remove(idx));
        } else {
            idx += 1;
        }
    }
    finished
}

/// Ensures `Arc<AtomicBool>` tokens can be checked consistently by tests and callers.
#[cfg(test)]
fn is_done(flag: &AtomicBool) -> bool {
    flag.load(std::sync::atomic::Ordering::Acquire)
}

/// RATRIX PATCH (v0.4.14): pure decision policy for reusing a recycled dedicated video texture's
/// slot index and generation without invalidating cached `wgpu::BindGroup`s.
///
/// When `preferred_index` is still present in `free_list`, we pop that exact index and preserve
/// `recycled_generation` (zero `next_texture_generation` bump) because the exact same
/// `wgpu::Texture` + `TextureView` handle is returning to the exact same `AtlasTextureId`.
/// If another texture claimed `preferred_index` in the meantime, we fall back to the top free
/// slot (or append) and allocate a fresh generation so no stale `BindGroup` at a different
/// `AtlasTextureId` can ever alias the wrong view.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct SlotReuseDecision {
    pub(crate) slot_index: Option<usize>,
    pub(crate) generation: u64,
    pub(crate) preserved_generation: bool,
}

pub(crate) fn select_recycled_slot_and_generation(
    free_list: &mut Vec<usize>,
    preferred_index: usize,
    recycled_generation: u64,
    next_texture_generation: &mut u64,
) -> SlotReuseDecision {
    if let Some(pos) = free_list.iter().rposition(|&idx| idx == preferred_index) {
        let slot_index = free_list.swap_remove(pos);
        return SlotReuseDecision {
            slot_index: Some(slot_index),
            generation: recycled_generation,
            preserved_generation: true,
        };
    }

    let slot_index = free_list.pop();
    let generation = *next_texture_generation;
    *next_texture_generation = next_texture_generation.wrapping_add(1);
    SlotReuseDecision {
        slot_index,
        generation,
        preserved_generation: false,
    }
}

/// RATRIX PATCH (v0.4.14): deterministic, thrash-free shrink tracker for `WgpuRendererCore`'s
/// `instance_data` storage buffer / texture.
///
/// After peak scenes grow `instance_data` above `baseline_capacity` (2 MiB), tracks consecutive
/// frames whose usage stays at or below `shrink_threshold` (50% of `baseline_capacity`, providing
/// hysteresis against grow/shrink ping-pong). Triggers a shrink back to `baseline_capacity` once
/// low usage persists for `cooldown_frames` frames OR `cooldown_duration` elapsed wall time.
#[derive(Clone, Debug)]
pub(crate) struct InstanceBufferShrinkTracker {
    baseline_capacity: u64,
    shrink_threshold: u64,
    cooldown_frames: u32,
    cooldown_duration: Duration,
    low_usage_frames: u32,
    low_usage_since: Option<Instant>,
}

impl InstanceBufferShrinkTracker {
    pub(crate) const DEFAULT_COOLDOWN_FRAMES: u32 = 60;
    pub(crate) const DEFAULT_COOLDOWN_DURATION: Duration = Duration::from_secs(2);

    pub(crate) fn new(baseline_capacity: u64) -> Self {
        Self::with_cooldown(
            baseline_capacity,
            Self::DEFAULT_COOLDOWN_FRAMES,
            Self::DEFAULT_COOLDOWN_DURATION,
        )
    }

    pub(crate) fn with_cooldown(
        baseline_capacity: u64,
        cooldown_frames: u32,
        cooldown_duration: Duration,
    ) -> Self {
        Self {
            baseline_capacity,
            shrink_threshold: baseline_capacity / 2,
            cooldown_frames: cooldown_frames.max(1),
            cooldown_duration,
            low_usage_frames: 0,
            low_usage_since: None,
        }
    }

    #[inline]
    pub(crate) fn baseline_capacity(&self) -> u64 {
        self.baseline_capacity
    }

    #[inline]
    pub(crate) fn reset(&mut self) {
        self.low_usage_frames = 0;
        self.low_usage_since = None;
    }

    /// Records a completed frame's `current_capacity`, peak `used_bytes`, and whether the buffer
    /// grew during this frame. Returns `true` when `instance_data` should shrink back to
    /// `baseline_capacity`.
    pub(crate) fn record_frame(
        &mut self,
        current_capacity: u64,
        used_bytes: u64,
        grew_this_frame: bool,
        now: Instant,
    ) -> bool {
        if current_capacity <= self.baseline_capacity
            || grew_this_frame
            || used_bytes > self.shrink_threshold
        {
            self.reset();
            return false;
        }

        self.low_usage_frames = self.low_usage_frames.saturating_add(1);
        let since = *self.low_usage_since.get_or_insert(now);
        let reached_frames = self.low_usage_frames >= self.cooldown_frames;
        let reached_duration = now.saturating_duration_since(since) >= self.cooldown_duration;

        if reached_frames || reached_duration {
            self.reset();
            true
        } else {
            false
        }
    }
}

/// RATRIX PATCH (v0.4.14): bounded 2-slot ping-pong staging buffer pool for dedicated video
/// texture uploads (`width >= 1024 || height >= 1024`).
///
/// With `wgpu::MemoryHints::Manual { suballocated_device_memory_block_size: 4 MiB..4 MiB }`,
/// `queue.write_texture` allocates and frees a fresh personal `VkDeviceMemory` staging buffer on
/// every 1080p/local-preview frame (`vkAllocateMemory + vkMapMemory + ~2,025 page faults +
/// vkFreeMemory` at 60 Hz). Keeping up to 2 reusable `MAP_WRITE | COPY_SRC` staging buffers
/// eliminates all steady-state per-frame Vulkan memory allocation and page faults while evicting
/// idle staging memory after `RECYCLED_DEDICATED_TTL` (`350 ms`) and on explicit purge.
pub(crate) const VIDEO_STAGING_POOL_CAP: usize = 2;
pub(crate) const VIDEO_STAGING_COPY_ROW_ALIGNMENT: u32 = 256;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct StagedUploadLayout {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) unpadded_bytes_per_row: u32,
    pub(crate) padded_bytes_per_row: u32,
    pub(crate) total_bytes: u64,
}

/// Computes the 256-byte row-aligned staging buffer layout required by `copy_buffer_to_texture`.
pub(crate) fn compute_staged_upload_layout(
    width: u32,
    height: u32,
    bytes_per_pixel: u32,
) -> Option<StagedUploadLayout> {
    if width == 0 || height == 0 || bytes_per_pixel == 0 {
        return None;
    }
    let unpadded_bytes_per_row = width.checked_mul(bytes_per_pixel)?;
    let padded_bytes_per_row =
        unpadded_bytes_per_row.checked_next_multiple_of(VIDEO_STAGING_COPY_ROW_ALIGNMENT)?;
    let total_bytes = u64::from(padded_bytes_per_row).checked_mul(u64::from(height))?;
    Some(StagedUploadLayout {
        width,
        height,
        unpadded_bytes_per_row,
        padded_bytes_per_row,
        total_bytes,
    })
}

/// Writes pixel rows from `src` into a row-aligned write-only staging destination via `write_at`,
/// optionally swizzling BGRA -> RGBA one row at a time (optimal sequential writes for
/// write-combining GPU staging buffers with zero full-frame intermediate allocation).
pub(crate) fn write_pixels_to_staged_rows(
    src: &[u8],
    dst_len: usize,
    layout: StagedUploadLayout,
    swizzle_bgra_to_rgba: bool,
    mut write_at: impl FnMut(usize, &[u8]),
) -> bool {
    let unpadded = layout.unpadded_bytes_per_row as usize;
    let padded = layout.padded_bytes_per_row as usize;
    let height = layout.height as usize;
    let expected_src = match unpadded.checked_mul(height) {
        Some(len) => len,
        None => return false,
    };
    let expected_dst = match padded.checked_mul(height) {
        Some(len) => len,
        None => return false,
    };
    if src.len() < expected_src || dst_len < expected_dst {
        return false;
    }

    if !swizzle_bgra_to_rgba {
        if unpadded == padded {
            write_at(0, &src[..expected_src]);
        } else {
            for row in 0..height {
                let src_start = row * unpadded;
                let dst_start = row * padded;
                write_at(dst_start, &src[src_start..src_start + unpadded]);
            }
        }
        return true;
    }

    if !unpadded.is_multiple_of(4) {
        return false;
    }
    let mut row_scratch = vec![0u8; unpadded];
    for row in 0..height {
        let src_row = &src[row * unpadded..row * unpadded + unpadded];
        let (src_chunks, _) = src_row.as_chunks::<4>();
        let (dst_chunks, _) = row_scratch.as_chunks_mut::<4>();
        for (src_px, dst_px) in src_chunks.iter().zip(dst_chunks.iter_mut()) {
            dst_px[0] = src_px[2];
            dst_px[1] = src_px[1];
            dst_px[2] = src_px[0];
            dst_px[3] = src_px[3];
        }
        write_at(row * padded, &row_scratch);
    }
    true
}

/// Copies pixel rows from `src` into a row-aligned mutable slice `dst` (used in unit tests).
#[cfg(test)]
pub(crate) fn copy_pixels_to_staged_rows(
    src: &[u8],
    dst: &mut [u8],
    layout: StagedUploadLayout,
    swizzle_bgra_to_rgba: bool,
) -> bool {
    write_pixels_to_staged_rows(
        src,
        dst.len(),
        layout,
        swizzle_bgra_to_rgba,
        |offset, chunk| {
            dst[offset..offset + chunk.len()].copy_from_slice(chunk);
        },
    )
}

/// One reusable staging buffer slot tracked by [`VideoStagingPool`].
pub(crate) struct VideoStagingSlot<B> {
    pub(crate) buffer: B,
    pub(crate) capacity: u64,
    pub(crate) ready: Arc<AtomicBool>,
    pub(crate) map_failed: Arc<AtomicBool>,
    pub(crate) last_used_at: Instant,
}

impl<B> VideoStagingSlot<B> {
    pub(crate) fn new_mapped(buffer: B, capacity: u64, now: Instant) -> Self {
        Self {
            buffer,
            capacity,
            ready: Arc::new(AtomicBool::new(true)),
            map_failed: Arc::new(AtomicBool::new(false)),
            last_used_at: now,
        }
    }

    #[inline]
    pub(crate) fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Acquire) && !self.map_failed.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn has_failed(&self) -> bool {
        self.map_failed.load(Ordering::Acquire)
    }

    #[inline]
    pub(crate) fn mark_in_flight(&mut self, now: Instant) {
        self.ready.store(false, Ordering::Release);
        self.map_failed.store(false, Ordering::Release);
        self.last_used_at = now;
    }
}

pub(crate) enum AcquireStagingOutcome<B> {
    Acquired {
        slot: VideoStagingSlot<B>,
        evicted: Vec<VideoStagingSlot<B>>,
    },
    Busy {
        evicted: Vec<VideoStagingSlot<B>>,
    },
}

/// Bounded 2-slot ping-pong staging buffer pool with best-fit reuse and idle TTL eviction.
pub(crate) struct VideoStagingPool<B> {
    slots: Vec<VideoStagingSlot<B>>,
    #[allow(dead_code)]
    allocations: u64,
    #[allow(dead_code)]
    reuses: u64,
    #[allow(dead_code)]
    evictions: u64,
}

impl<B> Default for VideoStagingPool<B> {
    fn default() -> Self {
        Self::new()
    }
}

impl<B> VideoStagingPool<B> {
    pub(crate) fn new() -> Self {
        Self {
            slots: Vec::with_capacity(VIDEO_STAGING_POOL_CAP),
            allocations: 0,
            reuses: 0,
            evictions: 0,
        }
    }

    #[inline]
    pub(crate) fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.slots.len()
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn allocations(&self) -> u64 {
        self.allocations
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn reuses(&self) -> u64 {
        self.reuses
    }

    #[cfg(test)]
    #[inline]
    pub(crate) fn evictions(&self) -> u64 {
        self.evictions
    }

    #[cfg(test)]
    #[allow(dead_code)]
    pub(crate) fn slots_mut(&mut self) -> &mut [VideoStagingSlot<B>] {
        &mut self.slots
    }

    /// Returns `true` when at least one pooled buffer is currently awaiting GPU completion +
    /// `map_async(MapMode::Write)` completion.
    pub(crate) fn has_in_flight(&self) -> bool {
        self.slots
            .iter()
            .any(|slot| !slot.is_ready() && !slot.has_failed())
    }

    /// Acquires a mapped staging buffer of at least `required_bytes` (up to `2x` oversized),
    /// reusing an existing ready slot whenever available, allocating up to `VIDEO_STAGING_POOL_CAP`
    /// slots, or returning `Busy` when both slots are currently in-flight on the GPU.
    pub(crate) fn acquire<F>(
        &mut self,
        required_bytes: u64,
        now: Instant,
        create_buffer: F,
    ) -> AcquireStagingOutcome<B>
    where
        F: FnOnce(u64) -> B,
    {
        let mut evicted = Vec::new();
        let mut idx = 0;
        while idx < self.slots.len() {
            if self.slots[idx].has_failed() {
                evicted.push(self.slots.remove(idx));
                self.evictions = self.evictions.saturating_add(1);
            } else {
                idx += 1;
            }
        }

        let max_reusable = required_bytes.saturating_mul(2);
        let best_match = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| {
                slot.is_ready() && slot.capacity >= required_bytes && slot.capacity <= max_reusable
            })
            .min_by_key(|(_, slot)| (slot.capacity, slot.last_used_at))
            .map(|(i, _)| i);

        if let Some(match_idx) = best_match {
            let mut slot = self.slots.remove(match_idx);
            slot.last_used_at = now;
            self.reuses = self.reuses.saturating_add(1);
            return AcquireStagingOutcome::Acquired { slot, evicted };
        }

        if self.slots.len() < VIDEO_STAGING_POOL_CAP {
            let buffer = create_buffer(required_bytes);
            self.allocations = self.allocations.saturating_add(1);
            return AcquireStagingOutcome::Acquired {
                slot: VideoStagingSlot::new_mapped(buffer, required_bytes, now),
                evicted,
            };
        }

        // Pool is at cap (2): replace the oldest ready size-mismatched slot if one exists.
        let oldest_ready = self
            .slots
            .iter()
            .enumerate()
            .filter(|(_, slot)| slot.is_ready())
            .min_by_key(|(_, slot)| slot.last_used_at)
            .map(|(i, _)| i);

        if let Some(evict_idx) = oldest_ready {
            evicted.push(self.slots.remove(evict_idx));
            self.evictions = self.evictions.saturating_add(1);
            let buffer = create_buffer(required_bytes);
            self.allocations = self.allocations.saturating_add(1);
            return AcquireStagingOutcome::Acquired {
                slot: VideoStagingSlot::new_mapped(buffer, required_bytes, now),
                evicted,
            };
        }

        AcquireStagingOutcome::Busy { evicted }
    }

    /// Returns a submitted staging slot to the pool, returning any overflow/failed slot for the
    /// caller to drop outside the atlas mutex.
    pub(crate) fn release(&mut self, slot: VideoStagingSlot<B>) -> Option<VideoStagingSlot<B>> {
        if slot.has_failed() {
            self.evictions = self.evictions.saturating_add(1);
            return Some(slot);
        }
        let evicted = if self.slots.len() >= VIDEO_STAGING_POOL_CAP {
            let oldest_idx = self
                .slots
                .iter()
                .enumerate()
                .min_by_key(|(_, s)| s.last_used_at)
                .map(|(i, _)| i)
                .unwrap_or(0);
            self.evictions = self.evictions.saturating_add(1);
            Some(self.slots.remove(oldest_idx))
        } else {
            None
        };
        self.slots.push(slot);
        evicted
    }

    /// Drains all slots that have been idle for at least `ttl` (or failed mapping).
    pub(crate) fn drain_expired(
        &mut self,
        now: Instant,
        ttl: Duration,
    ) -> Vec<VideoStagingSlot<B>> {
        let mut expired = Vec::new();
        let mut idx = 0;
        while idx < self.slots.len() {
            if self.slots[idx].has_failed()
                || now.saturating_duration_since(self.slots[idx].last_used_at) >= ttl
            {
                expired.push(self.slots.remove(idx));
                self.evictions = self.evictions.saturating_add(1);
            } else {
                idx += 1;
            }
        }
        expired
    }

    /// Immediately drains all pooled staging buffers (for `purge_recycled_dedicated`, `clear`,
    /// `unconfigure_surface`, `destroy`, `handle_device_lost`, and `Drop`).
    pub(crate) fn purge(&mut self) -> Vec<VideoStagingSlot<B>> {
        let drained = std::mem::take(&mut self.slots);
        self.evictions = self.evictions.saturating_add(drained.len() as u64);
        drained
    }

    /// Returns the shortest remaining TTL across all pooled staging buffers, or `None` if empty.
    pub(crate) fn next_expiry_delay(&self, now: Instant, ttl: Duration) -> Option<Duration> {
        self.slots
            .iter()
            .map(|slot| ttl.saturating_sub(now.saturating_duration_since(slot.last_used_at)))
            .min()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    #[test]
    fn stop_and_join_wakes_sleeping_reclaim_worker_immediately() {
        let controller = Arc::new(ReclaimController::new());
        let started = Arc::new(Barrier::new(2));
        let exited = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));

        let outcome = controller
            .schedule_reclaim("test-reclaim", Arc::clone(&done), {
                let controller = Arc::clone(&controller);
                let started = Arc::clone(&started);
                let exited = Arc::clone(&exited);
                move || {
                    let _guard = controller.reclaim_exit_guard();
                    let Some(target) = controller.take_next_pending() else {
                        return;
                    };
                    started.wait();
                    assert!(!is_done(&target));
                    // Would stall for 30s if stop did not wake the Condvar.
                    let keep_going = controller.wait_timeout(Duration::from_secs(30));
                    assert!(!keep_going);
                    exited.store(true, Ordering::Release);
                }
            })
            .expect("spawn reclaim");

        assert!(matches!(outcome, ScheduleOutcome::Spawned { .. }));
        started.wait();

        let start = Instant::now();
        let report = controller.stop_and_join();
        assert_eq!(
            report,
            StopReport {
                joined: 1,
                panicked: 0
            }
        );
        assert!(exited.load(Ordering::Acquire));
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(controller.active_handle_count(), 0);
    }

    #[test]
    fn stop_and_join_waits_for_inflight_poll_and_blocks_respawn() {
        let controller = Arc::new(ReclaimController::new());
        let in_poll = Arc::new(Barrier::new(2));
        let poll_finished = Arc::new(AtomicBool::new(false));
        let done = Arc::new(AtomicBool::new(false));

        controller
            .schedule_reclaim("test-reclaim-inflight", Arc::clone(&done), {
                let controller = Arc::clone(&controller);
                let in_poll = Arc::clone(&in_poll);
                let poll_finished = Arc::clone(&poll_finished);
                move || {
                    let _guard = controller.reclaim_exit_guard();
                    let _target = controller.take_next_pending().expect("pending");
                    in_poll.wait();
                    // Simulate an in-flight non-blocking driver poll completing shortly after stop.
                    thread::sleep(Duration::from_millis(40));
                    poll_finished.store(true, Ordering::Release);
                }
            })
            .expect("spawn reclaim");

        in_poll.wait();
        let report = controller.stop_and_join();
        assert_eq!(
            report,
            StopReport {
                joined: 1,
                panicked: 0
            }
        );
        assert!(poll_finished.load(Ordering::Acquire));

        let after_stop = controller
            .schedule_reclaim("test-reclaim-after-stop", done, || {
                panic!("must not spawn after stop")
            })
            .expect("schedule after stop");
        assert!(matches!(after_stop, ScheduleOutcome::NoSpawn));
        assert_eq!(controller.active_handle_count(), 0);
    }

    #[test]
    fn stop_and_join_joins_both_sweep_and_reclaim_including_retired_handles() {
        let controller = Arc::new(ReclaimController::new());
        let sweep_started = Arc::new(Barrier::new(2));
        let sweep_exited = Arc::new(AtomicBool::new(false));
        let reclaim_exited = Arc::new(AtomicBool::new(false));

        // First reclaim exits naturally, leaving a handle to be retired when the next spawns.
        let first_done = Arc::new(AtomicBool::new(true));
        let first_outcome = controller
            .schedule_reclaim("test-reclaim-1", first_done, {
                let controller = Arc::clone(&controller);
                move || {
                    let _guard = controller.reclaim_exit_guard();
                    let _ = controller.take_next_pending();
                }
            })
            .expect("spawn first reclaim");
        assert!(matches!(first_outcome, ScheduleOutcome::Spawned { .. }));

        // Wait until first reclaim finishes naturally and clears `reclaim_running`.
        while controller.lock().reclaim_running {
            thread::yield_now();
        }

        // Second reclaim stays blocked waiting on stop.
        let second_done = Arc::new(AtomicBool::new(false));
        let second_outcome = controller
            .schedule_reclaim("test-reclaim-2", second_done, {
                let controller = Arc::clone(&controller);
                let reclaim_exited = Arc::clone(&reclaim_exited);
                move || {
                    let _guard = controller.reclaim_exit_guard();
                    let _ = controller.take_next_pending();
                    let _ = controller.wait_timeout(Duration::from_secs(30));
                    reclaim_exited.store(true, Ordering::Release);
                }
            })
            .expect("spawn second reclaim");
        let finished = match second_outcome {
            ScheduleOutcome::Spawned { finished } => finished,
            ScheduleOutcome::NoSpawn => panic!("expected second reclaim spawn"),
        };
        let reaped = finished.len();
        ReclaimController::join_finished(finished);

        // Start sweep worker waiting on stop.
        let sweep_outcome = controller
            .spawn_sweep("test-sweep", {
                let controller = Arc::clone(&controller);
                let sweep_started = Arc::clone(&sweep_started);
                let sweep_exited = Arc::clone(&sweep_exited);
                move || {
                    let _guard = controller.sweep_exit_guard();
                    sweep_started.wait();
                    let keep_going = controller.wait_timeout(Duration::from_secs(30));
                    assert!(!keep_going);
                    sweep_exited.store(true, Ordering::Release);
                }
            })
            .expect("spawn sweep");
        match sweep_outcome {
            SweepOutcome::Spawned { finished } => ReclaimController::join_finished(finished),
            SweepOutcome::NoSpawn => panic!("expected sweep spawn"),
        }
        sweep_started.wait();

        let report = controller.stop_and_join();
        assert_eq!(report.joined + reaped, 3);
        assert_eq!(report.panicked, 0);
        assert!(sweep_exited.load(Ordering::Acquire));
        assert!(reclaim_exited.load(Ordering::Acquire));
        assert_eq!(controller.active_handle_count(), 0);

        let sweep_after_stop = controller
            .spawn_sweep("test-sweep-after-stop", || {
                panic!("must not spawn sweep after stop")
            })
            .expect("sweep after stop");
        assert!(matches!(sweep_after_stop, SweepOutcome::NoSpawn));
    }

    #[test]
    fn stop_and_join_handles_worker_panic_without_propagating() {
        let controller = Arc::new(ReclaimController::new());
        controller
            .schedule_reclaim("test-reclaim-panic", Arc::new(AtomicBool::new(false)), {
                let controller = Arc::clone(&controller);
                move || {
                    let _guard = controller.reclaim_exit_guard();
                    panic!("simulated panic");
                }
            })
            .expect("spawn panicking worker");

        let report = controller.stop_and_join();
        assert_eq!(
            report,
            StopReport {
                joined: 1,
                panicked: 1
            }
        );
        assert_eq!(controller.active_handle_count(), 0);
    }

    #[test]
    fn next_step_and_request_stop_transitions_follow_state_machine() {
        let controller = ReclaimController::new();
        assert!(!controller.is_stopped());
        assert!(matches!(
            controller.next_step_after_poll(),
            ReclaimStep::Continue
        ));

        let newer = Arc::new(AtomicBool::new(true));
        controller.lock().pending = Some(Arc::clone(&newer));
        match controller.next_step_after_poll() {
            ReclaimStep::NewTarget(flag) => assert!(Arc::ptr_eq(&flag, &newer)),
            ReclaimStep::Stop | ReclaimStep::Continue => panic!("expected NewTarget"),
        }

        controller.lock().sweep_running = true;
        controller.clear_sweep_running();
        assert!(!controller.lock().sweep_running);

        controller.request_stop();
        assert!(controller.is_stopped());
        assert!(matches!(
            controller.next_step_after_poll(),
            ReclaimStep::Stop
        ));
    }

    #[test]
    fn select_recycled_slot_and_generation_preserves_generation_when_preferred_slot_free() {
        let mut free_list = vec![1usize, 3, 5];
        let mut next_gen = 42u64;

        let decision = select_recycled_slot_and_generation(&mut free_list, 3, 17, &mut next_gen);
        assert_eq!(
            decision,
            SlotReuseDecision {
                slot_index: Some(3),
                generation: 17,
                preserved_generation: true,
            }
        );
        // Generation counter must NOT advance when reusing the same texture at its slot.
        assert_eq!(next_gen, 42);
        assert!(!free_list.contains(&3));
        assert_eq!(free_list.len(), 2);
    }

    #[test]
    fn select_recycled_slot_and_generation_bumps_generation_on_slot_collision() {
        let mut free_list = vec![1usize, 5];
        let mut next_gen = 42u64;

        // Preferred slot 3 is already occupied by another texture -> allocate a new slot + gen.
        let decision = select_recycled_slot_and_generation(&mut free_list, 3, 17, &mut next_gen);
        assert_eq!(
            decision,
            SlotReuseDecision {
                slot_index: Some(5),
                generation: 42,
                preserved_generation: false,
            }
        );
        assert_eq!(next_gen, 43);
        assert_eq!(free_list, vec![1]);

        // Empty free_list appends a fresh slot with a bumped generation.
        free_list.clear();
        let appended = select_recycled_slot_and_generation(&mut free_list, 3, 17, &mut next_gen);
        assert_eq!(
            appended,
            SlotReuseDecision {
                slot_index: None,
                generation: 43,
                preserved_generation: false,
            }
        );
        assert_eq!(next_gen, 44);
    }

    #[test]
    fn instance_buffer_shrink_tracker_shrinks_after_cooldown_without_thrashing() {
        let baseline = 2 * 1024 * 1024;
        let grown = 8 * 1024 * 1024;
        let mut tracker =
            InstanceBufferShrinkTracker::with_cooldown(baseline, 4, Duration::from_secs(10));
        assert_eq!(tracker.baseline_capacity(), baseline);
        let t0 = Instant::now();

        // Already at baseline -> never requests shrink.
        for frame in 0..8 {
            assert!(!tracker.record_frame(
                baseline,
                64 * 1024,
                false,
                t0 + Duration::from_millis(frame * 16),
            ));
        }

        // Usage hovering above 50% hysteresis threshold (1.2 MiB > 1 MiB) never shrinks.
        for frame in 0..8 {
            assert!(!tracker.record_frame(
                grown,
                1_200 * 1024,
                false,
                t0 + Duration::from_millis(frame * 16),
            ));
        }

        // 3 low-usage frames followed by 1 medium-usage spike resets cooldown (no thrashing).
        for frame in 0..3 {
            assert!(!tracker.record_frame(
                grown,
                512 * 1024,
                false,
                t0 + Duration::from_millis(frame * 16),
            ));
        }
        assert!(!tracker.record_frame(grown, baseline - 1, false, t0 + Duration::from_millis(64)));

        // 4 consecutive low-usage frames trigger shrink exactly once, then reset.
        for frame in 0..3 {
            assert!(!tracker.record_frame(
                grown,
                512 * 1024,
                false,
                t0 + Duration::from_millis(100 + frame * 16),
            ));
        }
        assert!(tracker.record_frame(grown, 512 * 1024, false, t0 + Duration::from_millis(148)));
        // Immediately after shrink, another low-usage frame starts a fresh streak (no double shrink).
        assert!(!tracker.record_frame(grown, 512 * 1024, false, t0 + Duration::from_millis(164)));
    }

    #[test]
    fn instance_buffer_shrink_tracker_supports_duration_cooldown_and_resets_on_grow() {
        let baseline = 2 * 1024 * 1024;
        let grown = 4 * 1024 * 1024;
        let mut tracker = InstanceBufferShrinkTracker::new(baseline);
        let t0 = Instant::now();

        // Frame that grew the buffer must never shrink even if final offset is low.
        assert!(!tracker.record_frame(grown, 1024, true, t0));

        // Sparse idle redraws (only 2 frames across > 2s) still shrink once duration elapses.
        assert!(!tracker.record_frame(grown, 64 * 1024, false, t0 + Duration::from_millis(100)));
        assert!(!tracker.record_frame(grown, 64 * 1024, false, t0 + Duration::from_millis(1_500)));
        assert!(tracker.record_frame(grown, 64 * 1024, false, t0 + Duration::from_millis(2_200)));
    }

    #[test]
    fn steady_state_60hz_alternating_video_slot_reuse_preserves_generation_without_bumps() {
        // Simulates double-buffered 60 Hz alternating RenderImage swaps for both 1920x1080 remote
        // share and 1024x1024 local preview slots: once both slots are warm, 120 consecutive swaps
        // must reuse the exact preferred slot with 0 next_texture_generation bumps.
        for &(slot_a, gen_a, slot_b, gen_b) in &[(0usize, 0u64, 1usize, 1u64), (2, 10, 3, 11)] {
            let mut free_list = vec![slot_a];
            let mut next_gen = gen_b + 1;
            let initial_next_gen = next_gen;

            for frame in 0..120usize {
                let (expected_slot, expected_gen, release_slot) = if frame % 2 == 0 {
                    (slot_a, gen_a, slot_b)
                } else {
                    (slot_b, gen_b, slot_a)
                };
                let decision = select_recycled_slot_and_generation(
                    &mut free_list,
                    expected_slot,
                    expected_gen,
                    &mut next_gen,
                );
                assert_eq!(
                    decision,
                    SlotReuseDecision {
                        slot_index: Some(expected_slot),
                        generation: expected_gen,
                        preserved_generation: true,
                    }
                );
                assert_eq!(next_gen, initial_next_gen);
                // Previous front frame is evicted at finish_frame() and returns to free_list.
                free_list.push(release_slot);
            }
        }
    }

    #[test]
    fn video_staging_pool_reuses_two_slots_at_60hz_with_zero_reallocations() {
        let layout_1080p = compute_staged_upload_layout(1920, 1080, 4).expect("1080p layout");
        assert_eq!(layout_1080p.unpadded_bytes_per_row, 7_680);
        assert_eq!(layout_1080p.padded_bytes_per_row, 7_680);
        assert_eq!(layout_1080p.total_bytes, 8_294_400);

        let mut pool: VideoStagingPool<u64> = VideoStagingPool::new();
        let mut next_buf_id = 1u64;
        let t0 = Instant::now();
        let mut prev_ready: Option<Arc<AtomicBool>> = None;

        // Simulate 120 frames at 60 Hz where Frame N's GPU copy completes right as Frame N+1
        // submits (so Frame 0 allocates slot 1, Frame 1 allocates slot 2, and Frames 2..120
        // ping-pong strictly across those 2 buffers with 0 reallocations).
        for frame in 0..120u64 {
            let now = t0 + Duration::from_millis(frame * 16);
            let outcome = pool.acquire(layout_1080p.total_bytes, now, |_cap| {
                let id = next_buf_id;
                next_buf_id += 1;
                id
            });
            let AcquireStagingOutcome::Acquired { mut slot, evicted } = outcome else {
                panic!("expected staging slot on frame {frame}");
            };
            assert!(evicted.is_empty());
            assert!(slot.buffer == 1 || slot.buffer == 2);

            // Simulate GPU finishing the previous frame right after acquiring the other slot.
            if let Some(prev) = prev_ready.take() {
                prev.store(true, Ordering::Release);
            }

            slot.mark_in_flight(now);
            prev_ready = Some(Arc::clone(&slot.ready));
            assert!(pool.release(slot).is_none());
            assert!(pool.len() <= VIDEO_STAGING_POOL_CAP);
        }

        assert_eq!(pool.len(), VIDEO_STAGING_POOL_CAP);
        assert_eq!(pool.allocations(), 2);
        assert_eq!(pool.reuses(), 118);
        assert_eq!(pool.evictions(), 0);
    }

    #[test]
    fn video_staging_pool_evicts_after_350ms_ttl_and_clears_immediately_on_purge() {
        let ttl = Duration::from_millis(350);
        let t0 = Instant::now();
        let mut pool: VideoStagingPool<u64> = VideoStagingPool::new();

        // Warm 2 slots at t0 and t0 + 16ms.
        let AcquireStagingOutcome::Acquired { slot: mut s1, .. } =
            pool.acquire(4_194_304, t0, |_| 1)
        else {
            panic!("slot 1");
        };
        s1.mark_in_flight(t0);
        assert!(pool.release(s1).is_none());

        let t1 = t0 + Duration::from_millis(16);
        let AcquireStagingOutcome::Acquired { slot: mut s2, .. } =
            pool.acquire(4_194_304, t1, |_| 2)
        else {
            panic!("slot 2");
        };
        s2.mark_in_flight(t1);
        assert!(pool.release(s2).is_none());
        assert_eq!(pool.len(), 2);

        // Before 350 ms: nothing expires.
        assert!(pool
            .drain_expired(t0 + Duration::from_millis(349), ttl)
            .is_empty());
        assert_eq!(pool.len(), 2);
        assert_eq!(
            pool.next_expiry_delay(t0 + Duration::from_millis(300), ttl),
            Some(Duration::from_millis(50))
        );

        // At 350 ms: slot 1 expires while slot 2 (used at +16 ms) stays alive for 16 ms more.
        let expired_one = pool.drain_expired(t0 + Duration::from_millis(350), ttl);
        assert_eq!(expired_one.len(), 1);
        assert_eq!(expired_one[0].buffer, 1);
        assert_eq!(pool.len(), 1);

        // Immediate purge clears remaining non-expired slots without waiting for TTL.
        let purged = pool.purge();
        assert_eq!(purged.len(), 1);
        assert_eq!(purged[0].buffer, 2);
        assert!(pool.is_empty());
        assert_eq!(
            pool.next_expiry_delay(t0 + Duration::from_millis(355), ttl),
            None
        );
        assert_eq!(pool.evictions(), 2);
    }

    #[test]
    fn video_staging_pool_returns_busy_when_both_slots_in_flight_and_handles_row_padding_and_swizzle(
    ) {
        let t0 = Instant::now();
        let mut pool: VideoStagingPool<u64> = VideoStagingPool::new();
        let size = 8_294_400;

        for id in 1..=2u64 {
            let AcquireStagingOutcome::Acquired { mut slot, .. } = pool.acquire(size, t0, |_| id)
            else {
                panic!("expected slot {id}");
            };
            slot.mark_in_flight(t0);
            assert!(pool.release(slot).is_none());
        }
        assert!(pool.has_in_flight());

        // Both slots in flight -> Busy (strictly capped at 2 slots, never allocates a 3rd).
        let busy = pool.acquire(size, t0, |_| panic!("must not allocate 3rd slot"));
        match busy {
            AcquireStagingOutcome::Busy { evicted } => assert!(evicted.is_empty()),
            AcquireStagingOutcome::Acquired { .. } => panic!("expected Busy outcome"),
        }
        assert_eq!(pool.allocations(), 2);

        // Verify non-256-aligned width (1400x2 BGRA -> 5600 unpadded, 5632 padded) and swizzle.
        let layout = compute_staged_upload_layout(1400, 2, 4).expect("1400x2 layout");
        assert_eq!(layout.unpadded_bytes_per_row, 5600);
        assert_eq!(layout.padded_bytes_per_row, 5632);
        assert_eq!(layout.total_bytes, 5632 * 2);

        let mut src = vec![0u8; 5600 * 2];
        src[0..4].copy_from_slice(&[0x10, 0x20, 0x30, 0xFF]);
        src[5600..5604].copy_from_slice(&[0xAA, 0xBB, 0xCC, 0xDD]);
        let mut dst = vec![0u8; layout.total_bytes as usize];

        assert!(copy_pixels_to_staged_rows(&src, &mut dst, layout, false));
        assert_eq!(&dst[0..4], &[0x10, 0x20, 0x30, 0xFF]);
        assert_eq!(&dst[5632..5636], &[0xAA, 0xBB, 0xCC, 0xDD]);

        assert!(copy_pixels_to_staged_rows(&src, &mut dst, layout, true));
        assert_eq!(&dst[0..4], &[0x30, 0x20, 0x10, 0xFF]);
        assert_eq!(&dst[5632..5636], &[0xCC, 0xBB, 0xAA, 0xDD]);
    }
}
