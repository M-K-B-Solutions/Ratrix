//! Windows working-set reclamation helper (`SetProcessWorkingSetSize`).

use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};

/// Zero-cost no-op during active calls on Windows.
///
/// Unlike Linux glibc `malloc_trim(0)`, Win32 `SetProcessWorkingSetSize(-1, -1)` trims active
/// UI and live WASAPI audio pages mid-call. Reserve working-set trimming strictly for
/// [`reclaim_idle_process_memory`] when closing to tray or after leaving a call.
#[inline]
pub fn reclaim_os_heap_memory() {}

/// Asks Windows to trim unused pages from the current process working set.
///
/// Called strictly off real-time audio/capture threads when idle (closing to tray or after
/// `LeaveCall` teardown finishes).
#[allow(unsafe_code)]
pub fn reclaim_idle_process_memory() {
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle and passing
    // `(usize::MAX, usize::MAX)` to `SetProcessWorkingSetSize` is the documented Win32 call
    // requesting a working-set trim without modifying persistent quota limits.
    let result = unsafe { SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX) };
    tracing::debug!(
        trimmed = result.is_ok(),
        "Executed SetProcessWorkingSetSize"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_memory_helpers_run_safely() {
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        buf[0] = 0x5A;
        drop(buf);
        reclaim_os_heap_memory();
        reclaim_idle_process_memory();
    }
}
