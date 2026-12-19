# RATRIX PATCH: gpui_platform_linux — Cap the background `Worker` pool at 4 threads

Vendored for Ratrix P02 Step D-2 (idle footprint). Wired in the workspace `Cargo.toml` via `[patch.crates-io]`.

| | |
|---|---|
| Upstream crate | `gpui_platform_linux` `0.3.0` from crates.io |
| crates.io checksum | `661f1ddbc3dd778f083f4bdffc931dfc13ad02c6d4c1b6b434c4b85dbcf12f51` |
| Upstream source | https://github.com/zed-industries/gpui, commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`, `crates/gpui_platform_linux` |
| License | `Apache-2.0`, unchanged (`LICENSE-APACHE`). Modified files carry `RATRIX PATCH` notices. |

Removed from the registry copy: `.cargo-ok`, `.cargo_vcs_info.json`, `Cargo.toml.orig`, `Cargo.lock`.
Everything else is byte-identical to the published crate, including the normalized `Cargo.toml`.

## Why

Upstream `LinuxDispatcher` spawns one `Worker-N` thread per logical CPU (12 on the dev machine). GPUI's
background executor is mostly idle in Ratrix; each extra worker only costs a stack and scheduler bookkeeping.

## What changed

- Worker count is `available_parallelism.clamp(2, 4)` (`unknown -> 2`). Upstream's floor of 2
  (`MIN_THREADS`) is kept so one long-running task cannot stall all background work on a one-CPU machine.
- The `Timer` thread and main-thread dispatch are unchanged.

Files:
- `src/linux/worker_pool.rs` (new, Ratrix-authored, dependency-free; its unit tests run via `tests/gpui_vendor_patches.rs`)
- `src/linux.rs` (modified)
- `src/linux/dispatcher.rs` (modified)

## Tests

This crate is excluded from the workspace and upstream's own test modules need Zed's GPUI `test-support`
setup, so `cargo test -p gpui_platform_linux` cannot run here. The patch logic lives in the dependency-free file listed
above, which `tests/gpui_vendor_patches.rs` compiles unchanged; it runs in `cargo test --workspace`.

## Upgrading GPUI

1. Copy the new release from `~/.cargo/registry/src/*/gpui_platform_linux-<ver>/`, remove the four files above.
2. Re-add the new file(s) unchanged and re-apply the diff below (all hunks are marked `RATRIX PATCH`).
3. If upstream gained an equivalent option, drop this patch and the `[patch.crates-io]` entry instead.
4. Verify with `cargo test -p ratrix-integration-tests --test gpui_vendor_patches --locked`.

## Diff against upstream (modified files)

```diff
--- a/src/linux.rs
+++ b/src/linux.rs
@@ -10,6 +10,7 @@
 mod text_system;
 #[cfg(feature = "wayland")]
 mod wayland;
+mod worker_pool; // RATRIX PATCH (P02 D-2): background worker pool cap.
 #[cfg(feature = "x11")]
 mod x11;
 
--- a/src/linux/dispatcher.rs
+++ b/src/linux/dispatcher.rs
@@ -25,13 +25,13 @@
     main_thread_id: thread::ThreadId,
 }
 
-const MIN_THREADS: usize = 2;
-
 impl LinuxDispatcher {
     pub fn new(main_sender: PriorityQueueCalloopSender<RunnableVariant>) -> Self {
         let (background_sender, background_receiver) = PriorityQueueReceiver::new();
-        let thread_count =
-            std::thread::available_parallelism().map_or(MIN_THREADS, |i| i.get().max(MIN_THREADS));
+        // RATRIX PATCH (P02 D-2): cap the pool at 4 instead of one worker per CPU.
+        let thread_count = super::worker_pool::worker_thread_count(
+            std::thread::available_parallelism().ok().map(|i| i.get()),
+        );
 
         let mut background_threads = (0..thread_count)
             .map(|i| {
```
