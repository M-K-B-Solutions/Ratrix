# RATRIX PATCH: webrtc-sys-build — Sanitize Linux `libwebrtc.a` PipeWire stubs

Vendored to prevent `libwebrtc.a(pipewire_stubs.o)` from shadowing system `libpipewire-0.3.so.0`.
Wired in the workspace `Cargo.toml` via `[patch.crates-io]`.

| | |
|---|---|
| Upstream crate | `webrtc-sys-build` `0.3.22` from crates.io |
| crates.io checksum | `9f7b1ca1aca42ba883ca4f6afadf6ce77f9692b25ac72510e5ead654ef2a0ebb` |
| License | `Apache-2.0`, unchanged |

## Why

LiveKit's prebuilt Linux `libwebrtc.a` archives `pipewire_stubs.o`, which exports weak-hidden `pw_*`
thunks that jump through NULL function pointers unless initialized by Chromium's portal stub loader.
When linked into `ratrix`, those weak-hidden thunks shadow `libpipewire-0.3.so.0` and crash PipeWire
calls (such as `pw_init`) at runtime.

## What changed

- On `target_os = "linux"`, before `webrtc-sys` emits `<webrtc_dir>/lib` and links `static=webrtc`,
  `webrtc_dir()` / `download_webrtc()` call `maybe_prepare_linux_sanitized_webrtc_lib(&dir)`.
- That step creates a cached, lock-guarded sanitized copy of `libwebrtc.a` (keyed by source stamp
  and `SANITIZE_FORMAT_VERSION = "v1"`) in which weak/global `pw_*` stub symbols inside
  `pipewire_stub*.o` members are renamed with prefix `__webrtc_disabled_stub_` and localized
  (`STB_LOCAL`) using `ar` / `nm` / `objcopy`.
- `modules_portal::InitializeStubs` is left intact, and the sanitized directory is emitted via
  `cargo:rustc-link-search=native=<sanitized_dir>` ahead of `<webrtc_dir>/lib`, along with
  `cargo:rustc-link-lib=dylib=pipewire-0.3`.
- Non-Linux targets (Windows MSVC) skip sanitization completely.
- The crate carries `#![forbid(unsafe_code)]` and unit tests covering archive member filtering and
  `nm` stub-symbol parsing.

Files:
- `Cargo.toml` (hand-written minimal manifest matching `webrtc-sys-build 0.3.22` dependencies)
- `src/lib.rs` (modified)

## Verification

- `cargo test -p ratrix-integration-tests --test pipewire_webrtc_link_regression --locked`
- `nm -D target/debug/ratrix | grep -E '\bU pw_init\b'` (and same check on `target/release/ratrix` in CI/release)

## Upgrading `webrtc-sys-build`

1. Diff upstream `webrtc-sys-build-<ver>/src/lib.rs` against `vendor/webrtc-sys-build/src/lib.rs`.
2. Re-apply the Linux PipeWire sanitization block (`maybe_prepare_linux_sanitized_webrtc_lib` and
   its helpers + `SANITIZE_FORMAT_VERSION`) and update `version` / dependencies in `Cargo.toml`.
3. Re-run `pipewire_webrtc_link_regression` and the `nm -D` `U pw_init` check.
4. If upstream LiveKit stops exporting shadowing `pw_*` stubs in `libwebrtc.a`, drop this vendor
   crate and its `[patch.crates-io]` entry.
