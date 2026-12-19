//! RATRIX PATCH (P02 D-2): size of the background `Worker` pool.
//!
//! Upstream spawns one `Worker-N` thread per logical CPU (minimum 2). GPUI's background
//! executor in a chat client is mostly idle, so beyond a few threads each extra worker only
//! costs a stack, a futex waiter and scheduler bookkeeping. The pool is capped at
//! [`MAX_WORKER_THREADS`]; upstream's floor of [`MIN_WORKER_THREADS`] is kept so a single
//! long-running task can never stall all background work on a one-CPU machine.
//!
//! Dependency-free on purpose: `tests/gpui_vendor_patches.rs` in the Ratrix workspace compiles
//! this exact file to run the tests below, because this vendored crate is not a workspace member.

/// Upstream's `MIN_THREADS`.
pub(crate) const MIN_WORKER_THREADS: usize = 2;

/// Ratrix cap on background workers.
pub(crate) const MAX_WORKER_THREADS: usize = 4;

/// Worker threads to spawn for `available_parallelism` logical CPUs (`None` when unknown).
pub(crate) fn worker_thread_count(available_parallelism: Option<usize>) -> usize {
    available_parallelism
        .unwrap_or(MIN_WORKER_THREADS)
        .clamp(MIN_WORKER_THREADS, MAX_WORKER_THREADS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_cpu_keeps_upstream_floor_of_two() {
        assert_eq!(worker_thread_count(Some(1)), 2);
    }

    #[test]
    fn small_machines_get_one_worker_per_cpu() {
        assert_eq!(worker_thread_count(Some(2)), 2);
        assert_eq!(worker_thread_count(Some(3)), 3);
        assert_eq!(worker_thread_count(Some(4)), 4);
    }

    #[test]
    fn large_machines_are_capped_at_four() {
        for cpus in [5, 8, 12, 32, 256] {
            assert_eq!(worker_thread_count(Some(cpus)), 4, "{cpus} CPUs");
        }
    }

    #[test]
    fn unknown_parallelism_uses_the_floor() {
        assert_eq!(worker_thread_count(None), MIN_WORKER_THREADS);
    }

    #[test]
    fn bounds_are_ordered() {
        assert!((1..=MAX_WORKER_THREADS).contains(&MIN_WORKER_THREADS));
    }
}
