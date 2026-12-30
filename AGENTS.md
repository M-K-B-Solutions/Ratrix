# Ratrix — Engineering & Architecture Rules

Full specification reference: `@docs/SPEC.md`

## Architectural Invariants (NEVER Violate)

1. **Platforms & Target Guards:**
   - Support **Linux** (primary: Wayland + PipeWire) and **Windows** (secondary: WGC + WASAPI) ONLY.
   - **Zero** `#[cfg(target_os = "macos")]`, **zero** `cfg(unix)` / `cfg!(unix)`, and **zero** ScreenCaptureKit/CoreAudio stubs. Always guard OS-specific code explicitly with `target_os = "linux"` or `target_os = "windows"`.
2. **Pure Rust & Licensing:**
   - Single native binary (`ratrix`). Never introduce Electron, Tauri, WebViews, HTML/CSS bridges, or custom cryptography.
   - Workspace license is `MIT OR Apache-2.0`. Never add GPL/AGPL-only crates. Avoid unnecessary dependencies.
3. **Crate Boundaries & `unsafe_code`:**
   - `[workspace.lints.rust] unsafe_code = "forbid"` applies across the entire workspace outside `crates/ratrix-media` (`deny`, allowed only where required for OS media/FFI bindings).
   - `crates/ratrix-ui` must remain pure UI/GPUI: **zero** imports of `matrix-sdk`, `livekit`, `ratrix-rtc`, or OS capture/audio crates.
4. **Tokio / GPUI Concurrency Boundary:**
   - GPUI runs on its own foreground executor. All `matrix-sdk`, `livekit`, SQLite, cache I/O, and network I/O MUST run on a dedicated background Tokio runtime communicating with `ratrix-ui` exclusively over bounded async channels (`flume` or `tokio::sync::mpsc`). Never block the GPUI foreground thread.
5. **Dynamic PipeWire Linkage (Linux):**
   - `webrtc-sys` bundles `libwebrtc.a(pipewire_stubs.o)`, which `vendor/webrtc-sys-build` strips on Linux. Linked `ratrix` binaries checked with `nm -D` MUST resolve `pw_init` dynamically as `U pw_init` from `libpipewire-0.3.so.0` (never a weak/local stub).
6. **Zero-Leak GPUI `RenderImage` Atlas Eviction:**
   - Every `Arc<RenderImage>` evicted from `MediaAssetCache`, retired from `VideoViewport`, or cleared on logout/window-close MUST call `cx.drop_image(...)` so GPUI frees GPU sprite-atlas VRAM immediately.
7. **Technical Neo-Brutalist Monochrome UI with Restrained Semantic Accents (`ratrix-theme`):**
   - Dark mode ONLY: pure neutral monochrome foundation (`#000000` to `#FFFFFF`, strictly `R == G == B` in `ratrix_theme::palette` / `MonoColor`) plus strictly scoped dark-first semantic accent tokens (`ratrix_theme::semantic` / `SemanticColor`) limited to Green (`OK`), Amber (`WARN`), and Red (`DANGER`).
   - No light theme, no theme switcher, no blue/slate grays, no decorative colors outside the three semantic states, no neon fills, no gradients, no blur, no soft shadows, and no rounded corners above `2px` (`0px` default). Every color must come from `ratrix-theme`.
8. **Developer Ownership Rule:**
   - Work in small, testable vertical slices. Never dump large untested subsystems in one turn.
   - Before writing code for a new module, briefly explain why the structs, traits, and channels are designed that way.
   - Every pure-logic module (state reducers, MSC2545 parser, MSC4577 rate limiter, encoder validation, cache policy) must ship with unit tests.

## Performance & Resource-Leak Prevention Invariants

Treat **CPU cycles, RAM (`PSS`/`Private_Dirty`/`heap_plus_anon`), and VRAM** as hard engineering constraints alongside correctness. Every slice and PR MUST enforce:

- **CPU Cycles & Idle Discipline:**
  - Target `~0%` idle CPU: zero busy loops, zero unnecessary polling timers, and zero full-window GPUI re-renders when state has not changed.
  - Debounce and coalesce sync, UI, and telemetry ticks instead of processing redundant updates.
  - Keep audio RT callbacks (`fill_output` / capture) 100% wait-free and allocation-free (no locks, I/O, or heap allocations on the audio thread).
  - Avoid per-frame CPU pixel copies/conversions on hot video paths; prefer direct GPU, NV12, or SIMD paths.
- **Memory (`PSS`, `Private_Dirty`, `heap_plus_anon`) Discipline:**
  - Pre-allocate and reuse frame and audio buffers instead of allocating per frame or per event.
  - Bound every in-memory cache with explicit max entry and byte limits, and ship a deterministic eviction unit test.
  - Drop or shrink transient call, screenshare, and modal buffers immediately on teardown—never lazily on next open.
  - Store every Tokio task, ringtone loop, or debounce timer in a single-owner handle (`JoinHandle` / `AbortHandle` / cancellation token) and cancel it on logout, room switch, call end, and tray hide.
  - Gate on real memory, not shared-mapping noise: raw `rss_mb` spikes driven by kernel shared/file hugepages (`shared_clean_mb` + `file_pmd_mapped_mb` >= 70% of RSS delta with `pss_mb` and `private_dirty_mb` passing) downgrade to `INFO` (`shared-mapping-noise`); real `pss_mb`, `private_dirty_mb`, `heap_plus_anon_mb`, VRAM, FD, and thread regressions fail hard.
- **VRAM & GPU Handle Discipline:**
  - Call `cx.drop_image(...)` on every evicted, replaced, or cleared `Arc<RenderImage>`.
  - Release GPU textures, video pools, staging buffers, and NVENC/NVDEC surfaces immediately when a stream or call stops (zero sticky VRAM delta post-disconnect).
  - Hook every new texture, canvas, or audio buffer subsystem into the day-1 `close_to_tray` teardown path to preserve `0.0 MB` VRAM teardown (`closed_to_tray` `vram_mb.max <= 5.0 MB` hard gate).
  - Zero per-event OS handles: never open extra PipeWire/WASAPI streams or unmanaged threads (mix in-call cues into the active playback stream); wrap all OS media handles in RAII drop guards.
- **Mandatory Pre-Merge Verification:**
  - Every change touching UI render loops, sync, audio, video, or media MUST pass `python3 scripts/perf_baseline.py --auto --sample-seconds 5 --settle-seconds 3 --compare <latest-baseline> --fail-on-regression` on `integrate/vX.Y.Z` before fast-forwarding `main` (checking CPU%, `PSS`, `Private_Dirty`, `VRAM`, threads, FDs, and `closed_to_tray`).

## Mandatory "Test or Build a Tool" Rule

- **Bug Fixes:** Whenever fixing a bug that is not already covered by an automated check, you MUST add a deterministic regression test that **fails without the fix and passes with it**.
- **New Behaviors (Protocol / Media / UX):** Any new behavior that cannot be covered purely by unit tests MUST extend `scripts/local_test_stack.py`, `scripts/ratrix_live_audit.py`, or add a focused integration test / test harness tool (if written in Python, it MUST include a deterministic `--self-test` mode).
- **Completion Gate:** Never declare a slice or task finished without running all relevant gates below and reporting exact observed pass/fail counts.

## Available Testing & Audit Toolkit

### 1. Static & Compile Gates
- Format check:
  `cargo fmt --all -- --check`
- Full workspace check (with current `CUDA_HOME` if configured):
  `cargo check --workspace --all-targets --locked`
- Non-CUDA fallback build check (must always stay green):
  `env -u CUDA_HOME cargo check --workspace --all-targets --locked`
- Feature-decoupled crate checks:
  `cargo check -p ratrix-core --no-default-features --locked`
  `cargo check -p ratrix-rtc --no-default-features --locked`
- Strict lints:
  `cargo clippy --workspace --all-targets -- -D warnings`
- Windows MSVC pre-flight from Linux (`cargo-xwin`):
  `scripts/check-windows.sh` (or `scripts/check-windows.sh --clippy`)

### 2. Unit & Cross-Crate Integration Suites
- Full workspace test suite:
  `cargo test --workspace --locked`
- Integration & regression suites in `tests/`:
  - `cargo test -p ratrix-integration-tests --test pipewire_webrtc_link_regression --locked`
  - `cargo test -p ratrix-integration-tests --test v020_feature_matrix --locked`
  - `cargo test -p ratrix-integration-tests --test v030_feature_matrix --locked`
  - `cargo test -p ratrix-integration-tests --test v031_feature_matrix --locked`

### 3. Live Matrix + LiveKit Local Stack (`scripts/local_test_stack.py`)
- Offline deterministic harness check:
  `python3 scripts/local_test_stack.py --self-test`
- Unattended E2E (Continuwuity + LiveKit SFU + MatrixRTC JWT focus + headless Ratrix audit):
  `python3 scripts/local_test_stack.py --mode auto`
- Interactive QA with live audit (supports `--runtime kiri|docker|podman`, `--bin <path>`, `--require-nvenc`, `--expect-screenshare-audio`, `--expect-voice-note`, `--share-cycles <n>`):
  `python3 scripts/local_test_stack.py --mode interactive`
- **Isolation Invariant:** Always run live tests with isolated temporary XDG directories (`XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME`, `RATRIX_STORE_DIR`). **NEVER** touch `~/.config/ratrix` or `~/.local/share/ratrix`.

### 4. Live Client Audit & Performance Profiler
- Live audit offline self-test (parser, PipeWire `nm -D`, RSS, XDG isolation):
  `python3 scripts/ratrix_live_audit.py --self-test`
- Live audit against a compiled binary:
  `python3 scripts/ratrix_live_audit.py --mode idle --binary ./target/release/ratrix --xdg-root /tmp/ratrix-audit-xdg`
  `python3 scripts/ratrix_live_audit.py --mode interactive --binary ./target/release/ratrix --xdg-root /tmp/ratrix-audit-xdg`
- Performance & action-correlation profiler:
  `python3 scripts/perf_profile.py --self-test`
  `python3 scripts/perf_profile.py --bin ./target/release/ratrix --store-dir /tmp/ratrix-live`

## Release Checklist

- **MANDATORY Dual Release Notes (Before Every Push or Tag):** On every release/update prep **before pushing or tagging the repo**, any bump in `Cargo.toml` (`[workspace.package].version`) MUST update both release note files in the same release commit:
  1. `CHANGELOG.md` — full technical release notes for developers and operators.
  2. `assets/whats_new.json` — plain-language, end-user highlights (no crate names, commit hashes, function names, or protocol jargon) with OS-tagged `all` / `linux` / `windows` arrays and `other_os_note` copy (`for_linux` / `for_windows`).
- **Automated Gate:** `python3 scripts/validate_packaging.py` enforces that `assets/whats_new.json` parses cleanly, contains an entry matching `Cargo.toml`'s `workspace.package.version`, and has at least one non-empty bullet across `all` / `linux` / `windows`.
- **Current Baseline (`v0.5.2`) Key Modules & Guards:**
  - `crates/ratrix-media/src/dual_compositor.rs` (zero-alloc 60 Hz dual-app screenshare compositor), `crates/ratrix-media/src/hotkeys.rs` + `linux/hotkeys.rs` / `windows/hotkeys.rs` (cross-platform global shortcuts), `crates/ratrix-ui/src/keybindings.rs` (in-app keybindings registry/recorder), `crates/ratrix-core/src/pagination.rs` (pure backward pagination cursor/fallback logic), `crates/ratrix-ui/src/whats_new.rs` (embedded OS-aware release popup).
  - `crates/ratrix-theme/src/runtime.rs` + `crates/ratrix/src/desktop/theme_watcher.rs` (locked monochrome default with optional lock-free runtime overrides via `colors.toml` / `$RATRIX_THEME_FILE`, regular UTF-8 files `<= 64 KiB`, `spawn_blocking` I/O, instant revert on removal, and zero-CPU pause while hidden to tray; documented in `docs/THEMING.md`).
  - Room-key backup fetches MUST use `BackupDownloadStrategy::Manual` via `BackupKeyFetchCoordinator` (singleflight, `<= 2` concurrency, 404 negative cache, 429 cooldown) — never re-enable bulk startup downloads.
  - Linux `crates/ratrix/src/startup_env.rs` pins `VK_DRIVER_FILES` on proprietary-NVIDIA-only hosts (respecting user overrides) alongside `vendor/gpui_renderer_wgpu` hardware-first adapter ranking to avoid `lavapipe`/`libLLVM` fallback.
