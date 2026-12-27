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
    sync::{atomic::AtomicBool, Arc, Condvar, Mutex, MutexGuard},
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{atomic::Ordering, Barrier};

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
}
