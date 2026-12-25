//! Bounded OS heap reclamation and arena-cap helpers for Linux glibc (`mallopt`, `malloc_trim(0)`).

/// glibc `<malloc.h>` constant for capping the maximum number of dynamic malloc arenas.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
const M_ARENA_MAX: core::ffi::c_int = -8;

/// Default maximum glibc malloc arenas on Linux (reduces post-call `Private_Dirty` retention).
#[cfg(any(all(target_os = "linux", target_env = "gnu"), test))]
pub const DEFAULT_GLIBC_ARENA_MAX: i32 = 2;

/// Returns `true` when Ratrix should apply its default `M_ARENA_MAX = 2` cap (i.e. the user has
/// not explicitly configured a non-empty `MALLOC_ARENA_MAX` environment variable).
#[cfg(any(all(target_os = "linux", target_env = "gnu"), test))]
#[inline]
pub fn should_apply_default_arena_limit(env_val: Option<&str>) -> bool {
    !matches!(env_val.map(str::trim), Some(s) if !s.is_empty())
}

/// Caps glibc dynamic malloc arenas to [`DEFAULT_GLIBC_ARENA_MAX`] (`2`) at process startup on
/// Linux GNU targets unless the user already set `MALLOC_ARENA_MAX`.
///
/// Must be called strictly single-threaded before Tokio, GPUI, or media threads spawn so the cap
/// takes effect across direct binary launches, `.deb`/`.rpm`, and AppImage alike.
#[cfg(all(target_os = "linux", target_env = "gnu"))]
#[allow(unsafe_code)]
pub fn configure_glibc_arena_limit() -> bool {
    let user_override = std::env::var("MALLOC_ARENA_MAX").ok();
    if !should_apply_default_arena_limit(user_override.as_deref()) {
        return false;
    }

    extern "C" {
        fn mallopt(param: core::ffi::c_int, value: core::ffi::c_int) -> core::ffi::c_int;
    }

    // SAFETY: `mallopt(M_ARENA_MAX, 2)` takes two scalar integers with no pointer/aliasing
    // requirements and is invoked strictly single-threaded at process startup before threads spawn.
    unsafe { mallopt(M_ARENA_MAX, DEFAULT_GLIBC_ARENA_MAX) != 0 }
}

/// Zero-cost no-op on non-GNU Linux targets.
#[cfg(not(all(target_os = "linux", target_env = "gnu")))]
#[inline]
pub fn configure_glibc_arena_limit() -> bool {
    false
}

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

/// Reclaims freed process memory when idle (closing to tray or after leaving a call).
///
/// On Linux glibc this delegates directly to [`reclaim_os_heap_memory`] (`malloc_trim(0)`).
#[inline]
pub fn reclaim_idle_process_memory() {
    reclaim_os_heap_memory();
}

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

    #[test]
    fn arena_limit_respects_explicit_malloc_arena_max_override() {
        assert_eq!(DEFAULT_GLIBC_ARENA_MAX, 2);
        assert!(should_apply_default_arena_limit(None));
        assert!(should_apply_default_arena_limit(Some("")));
        assert!(should_apply_default_arena_limit(Some("   ")));
        assert!(!should_apply_default_arena_limit(Some("4")));
        assert!(!should_apply_default_arena_limit(Some("1")));
        // Safe to invoke idempotently in tests without panicking or corrupting allocations.
        let _ = configure_glibc_arena_limit();
        let probe = vec![1u8; 4096];
        assert_eq!(probe[0], 1);
    }
}
