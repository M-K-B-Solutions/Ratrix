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
}
