# RATRIX PATCH: gpui_platform_linux — Worker Pool Cap, External Wayland Activation Token & X11 `WM_CLASS`

Vendored for Ratrix P02 Step D-2 (idle footprint), KDE Plasma Wayland tray activation, and X11 `WM_CLASS` creation-time emission. Wired in the workspace `Cargo.toml` via `[patch.crates-io]`.

| | |
|---|---|
| Upstream crate | `gpui_platform_linux` `0.3.0` from crates.io |
| crates.io checksum | `661f1ddbc3dd778f083f4bdffc931dfc13ad02c6d4c1b6b434c4b85dbcf12f51` |
| Upstream source | https://github.com/zed-industries/gpui, commit `531fd5df2f7fb9c6f8406f885c5254dfa5755ba9`, `crates/gpui_platform_linux` |
| License | `Apache-2.0`, unchanged (`LICENSE-APACHE`). Modified files carry `RATRIX PATCH` notices. |

Removed from the registry copy: `.cargo-ok`, `.cargo_vcs_info.json`, `Cargo.toml.orig`, `Cargo.lock`.
Everything else is byte-identical to the published crate, including the normalized `Cargo.toml`.

## Why

1. **Worker pool cap (P02 D-2):** Upstream `LinuxDispatcher` spawns one `Worker-N` thread per logical CPU (12 on the dev machine). GPUI's background executor is mostly idle in Ratrix; each extra worker only costs a stack and scheduler bookkeeping.
2. **External `xdg_activation_v1` token handoff (KDE Plasma Wayland):** Upstream `WaylandClient` only reads `XDG_ACTIVATION_TOKEN` once at process startup, and `WaylandWindow::activate()` self-mints a token without a fresh compositor serial when no GPUI window has focus—causing KWin to flash "demands attention" instead of raising/focusing a tray-restored window. Passing the compositor-issued token from `ksni::current_xdg_activation_token()` through a thread-safe `Mutex<Option<String>>` avoids `std::env::set_var` and lets KWin focus both newly reopened and existing minimized/unfocused windows.
3. **X11 `WM_CLASS` creation-time emission and flush:** Upstream `gpui_platform_linux` `0.3.0` already NUL-separates and NUL-terminates `instance\0class\0` inside `X11Window::set_app_id`, but `X11WindowState::new` ignores `params.app_id` (unlike Wayland, which sets `app_id` during window creation) and `X11Window::set_app_id` omits `xcb_flush`. Writing `WM_CLASS` in `X11WindowState::new` via a shared formatter and flushing in `set_app_id` ensures X11 window managers always observe `WM_CLASS` before `MapWindow`.

## What changed

- **Worker pool cap:** Worker count is `available_parallelism.clamp(2, 4)` (`unknown -> 2`). Upstream's floor of 2 (`MIN_THREADS`) is kept so one long-running task cannot stall all background work on a one-CPU machine. The `Timer` thread and main-thread dispatch are unchanged.
- **External Wayland activation token:** `set_pending_activation_token(Option<String>)` stores a one-shot external `xdg_activation_v1` token in a `Mutex<Option<String>>`. Both `WaylandClientState::consume_startup_activation_token()` (called by `WaylandClient::open_window()`) and `WaylandWindow::activate()` consume it first and call `xdg_activation_v1::activate(token, &surface)` directly.
- **X11 `WM_CLASS` creation-time emission:** `format_wm_class_property(app_id)` formats `instance\0class\0` (stripping embedded NUL bytes and returning empty on blank input). `X11WindowState::new` sets `WM_CLASS` from `params.app_id` before flushing/mapping, and `X11Window::set_app_id` reuses the formatter and calls `xcb_flush`.

Files:
- `src/linux/worker_pool.rs` (new, Ratrix-authored, dependency-free; its unit tests run via `tests/gpui_vendor_patches.rs`)
- `src/linux/activation_token.rs` (new, Ratrix-authored, dependency-free; its unit tests run via `tests/gpui_vendor_patches.rs`)
- `src/linux/x11/wm_class.rs` (new, Ratrix-authored, dependency-free; its unit tests run via `tests/gpui_vendor_patches.rs`)
- `src/gpui_platform_linux.rs` (modified — re-exports `set_pending_activation_token`)
- `src/linux.rs` (modified)
- `src/linux/dispatcher.rs` (modified)
- `src/linux/wayland/client.rs` (modified)
- `src/linux/wayland/window.rs` (modified)
- `src/linux/x11.rs` (modified)
- `src/linux/x11/window.rs` (modified)

## Release shared `WgpuContext` when last window closes (tray idle VRAM/FD reclamation)

When the user closes the last window to the system tray, `WaylandWindow::drop` / `X11Window::drop`
drops `state.renderer`, yet `drop_window()` left `state.gpu_context` (`Rc<RefCell<Option<WgpuContext>>>`)
alive — pinning the Vulkan device/queue/instance (~62–74 MiB VRAM, ~30 `/dev/nvidia*` FDs, and Vulkan
threads) while hidden in the tray.

- Added dependency-free `src/linux/gpu_lifecycle.rs` (`should_release_gpu_context_on_window_drop`)
  and wired it into `tests/gpui_vendor_patches.rs`.
- `WaylandClientStatePtr::drop_window` and `X11ClientStatePtr::drop_window` now call
  `state.gpu_context.borrow_mut().take()` when `state.windows.is_empty()` and drop the `WgpuContext`
  strictly after releasing the `RefCell` borrow.
- `WgpuRenderer::new` already lazily recreates `WgpuContext` from `None` when the window reopens.
- `WaylandClient::open_window` and `X11Client::open_window` now copy `state.compositor_gpu` instead
  of calling `.take()` so recreating `WgpuContext` after tray restore keeps the compositor GPU
  hint on hybrid iGPU+dGPU laptops.

## Tests

This crate is excluded from the workspace and upstream's own test modules need Zed's GPUI `test-support`
setup, so `cargo test -p gpui_platform_linux` cannot run here. The patch logic lives in the dependency-free files listed
above, which `tests/gpui_vendor_patches.rs` compiles unchanged alongside source-guard tests; it runs in `cargo test --workspace`.

## Upgrading GPUI

1. Copy the new release from `~/.cargo/registry/src/*/gpui_platform_linux-<ver>/`, remove the four files above.
2. Re-add the new file(s) unchanged and re-apply the diff below (all hunks are marked `RATRIX PATCH`).
3. If upstream gained an equivalent option, drop that hunk (or the whole patch + `[patch.crates-io]` entry).
4. Verify with `cargo test -p ratrix-integration-tests --test gpui_vendor_patches --locked`.

## Diff against upstream (modified files)

```diff
--- a/src/gpui_platform_linux.rs
+++ b/src/gpui_platform_linux.rs
@@ -1,4 +1,5 @@
 #![cfg(any(target_os = "linux", target_os = "freebsd"))]
 mod linux;
 
-pub use linux::{current_platform, linux_platform};
+// RATRIX PATCH: re-export thread-safe external xdg_activation_v1 token handoff.
+pub use linux::{current_platform, linux_platform, set_pending_activation_token};
--- a/src/linux.rs
+++ b/src/linux.rs
@@ -1,3 +1,4 @@
+mod activation_token; // RATRIX PATCH: thread-safe external xdg_activation_v1 token handoff.
 mod dispatcher;
 mod display_connection;
 mod headless;
@@ -10,12 +11,14 @@
 mod text_system;
 #[cfg(feature = "wayland")]
 mod wayland;
+mod worker_pool; // RATRIX PATCH (P02 D-2): background worker pool cap.
 #[cfg(feature = "x11")]
 mod x11;
 
 #[cfg(any(feature = "wayland", feature = "x11"))]
 mod xdg_desktop_portal;
 
+pub use activation_token::{set_pending_activation_token, take_pending_activation_token};
 pub use dispatcher::*;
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
--- a/src/linux/wayland/client.rs
+++ b/src/linux/wayland/client.rs
@@ -561,8 +561,12 @@
 
 impl WaylandClientState {
     fn consume_startup_activation_token(&mut self, surface: &wl_surface::WlSurface) {
-        let Some(startup_activation_token) = self.startup_activation_token.take() else {
+        // RATRIX PATCH: consume a freshly staged external xdg_activation_v1 token (e.g. from
+        // SNI tray activation) ahead of any startup token so KWin focuses reopened windows.
+        let activation_token = crate::linux::take_pending_activation_token()
+            .or_else(|| self.startup_activation_token.take());
+        let Some(activation_token) = activation_token else {
             return;
         };
         let Some(activation) = self.globals.activation.as_ref() else {
             return;
         };
-        activation.activate(startup_activation_token, surface);
+        activation.activate(activation_token, surface);
     }
 }
--- a/src/linux/wayland/window.rs
+++ b/src/linux/wayland/window.rs
@@ -1910,9 +1910,16 @@
     fn activate(&self) {
         let state = self.borrow();
-        if let (Some(activation), Some(app_id)) = (&state.globals.activation, state.app_id.clone())
-        {
-            let token = activation.get_activation_token(
+        if let Some(activation) = &state.globals.activation {
+            // RATRIX PATCH: if an external xdg_activation_v1 token (e.g. from SNI tray
+            // activation) was staged, activate directly with it so KWin raises/focuses the
+            // window instead of flashing demands-attention.
+            if let Some(external_token) = crate::linux::take_pending_activation_token() {
+                activation.activate(external_token, &state.surface);
+                return;
+            }
+            if let Some(app_id) = state.app_id.clone() {
+                let token = activation.get_activation_token(
                 ...
--- a/src/linux/x11.rs
+++ b/src/linux/x11.rs
@@ -2,6 +2,7 @@
 mod clipboard;
 mod display;
 mod event;
 mod window;
+mod wm_class; // RATRIX PATCH: ICCCM-compliant WM_CLASS formatting and creation-time emission.
 mod xim_handler;
--- a/src/linux/x11/window.rs
+++ b/src/linux/x11/window.rs
@@ -623,6 +623,23 @@
                     ),
                 )?;
             }
+
+            // RATRIX PATCH: write ICCCM WM_CLASS (instance\0class\0) during window creation so
+            // window managers observe it before the window is mapped even if set_app_id is not
+            // called separately.
+            if let Some(app_id) = params.app_id.as_deref() {
+                let wm_class = super::wm_class::format_wm_class_property(app_id);
+                if !wm_class.is_empty() {
+                    check_reply(
+                        || "X11 ChangeProperty8 for WM_CLASS failed.",
+                        xcb.change_property8(
+                            xproto::PropMode::REPLACE,
+                            x_window,
+                            xproto::AtomEnum::WM_CLASS,
+                            xproto::AtomEnum::STRING,
+                            &wm_class,
+                        ),
+                    )?;
+                }
+            }
@@ -1627,10 +1644,11 @@
     fn set_app_id(&mut self, app_id: &str) {
-        let mut data = Vec::with_capacity(app_id.len() * 2 + 2);
-        data.extend(app_id.bytes()); // instance https://unix.stackexchange.com/a/494170
-        data.push(b'\0');
-        data.extend(app_id.bytes()); // class
-        data.push(b'\0');
+        // RATRIX PATCH: reuse shared ICCCM WM_CLASS formatter and flush immediately.
+        let data = super::wm_class::format_wm_class_property(app_id);
+        if data.is_empty() {
+            return;
+        }
 
         check_reply(
             || "X11 ChangeProperty8 for WM_CLASS failed.",
             self.0.xcb.change_property8(
                 xproto::PropMode::REPLACE,
                 self.0.x_window,
                 xproto::AtomEnum::WM_CLASS,
                 xproto::AtomEnum::STRING,
                 &data,
             ),
         )
         .log_err();
+        xcb_flush(&self.0.xcb);
     }
```
