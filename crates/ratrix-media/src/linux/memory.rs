//! Bounded OS heap reclamation helpers for Linux glibc (`malloc_trim(0)`).

/// Releases free top-of-heap pages and trimmed arenas back to the OS on Linux glibc.
///
/// Called strictly off real-time audio/capture threads via `tokio::task::spawn_blocking`
/// right after dropping large media session buffers (`StopScreenshare`, `LeaveCall`).
/// Compiles to a zero-cost no-op on Windows and non-GNU targets.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub fn reclaim_os_heap_memory() {
    extern "C" {
        fn malloc_trim(pad: usize) -> core::ffi::c_int;
    }

    // SAFETY: `malloc_trim(0)` is a thread-safe glibc heap-reclamation entrypoint taking a
    // scalar padding value with no pointer, lifetime, or aliasing preconditions.
    let trimmed = unsafe { malloc_trim(0) };
    tracing::debug!(trimmed = trimmed != 0, "Executed glibc malloc_trim(0)");
}

/// Zero-cost no-op on non-GNU Linux targets.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[inline]
pub fn reclaim_os_heap_memory() {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reclaim_os_heap_memory_runs_safely_after_large_allocation_drop() {
        let mut buf = vec![0u8; 8 * 1024 * 1024];
        for chunk in buf.chunks_mut(4096) {
            chunk[0] = 0x5A;
        }
        assert_eq!(buf[0], 0x5A);
        drop(buf);

        reclaim_os_heap_memory();

        let next = vec![0xA5u8; 1024];
        assert_eq!(next.len(), 1024);
        assert_eq!(next[0], 0xA5);
    }
}
