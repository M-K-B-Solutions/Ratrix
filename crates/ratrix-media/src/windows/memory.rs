//! Windows working-set reclamation helper (`SetProcessWorkingSetSize`).

use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};

/// Asks Windows to trim unused pages from the current process working set.
///
/// Called off real-time audio/capture threads after dropping large media buffers or hiding to
/// the system tray.
#[allow(unsafe_code)]
pub fn reclaim_os_heap_memory() {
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
    fn reclaim_os_heap_memory_runs_safely() {
        let mut buf = vec![0u8; 4 * 1024 * 1024];
        buf[0] = 0x5A;
        drop(buf);
        reclaim_os_heap_memory();
    }
}
