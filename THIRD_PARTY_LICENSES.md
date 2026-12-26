# Third-Party Licenses

Ratrix itself is dual-licensed under **`MIT OR Apache-2.0`** (see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)).

The workspace enforces zero `GPL`-only, `AGPL`-only, or `LGPL`-only crates in its dependency graph (verified in CI via `cargo metadata --format-version 1 --locked`).

## Core SDK & Platform Dependencies

In the modernized `Cargo.lock` dependency graph (`1,042` resolved packages: `7` workspace crates and `1,035` third-party crates), the primary UI, Matrix, and WebRTC/LiveKit SDK crates are:

| Crate | Version | SPDX License | Upstream Repository |
| :--- | :--- | :--- | :--- |
| `gpui` | `0.3.0` | `Apache-2.0` | https://github.com/zed-industries/gpui |
| `gpui_platform` | `0.3.0` | `Apache-2.0` | https://github.com/zed-industries/gpui |
| `wgpu` | `31.0.1` | `MIT OR Apache-2.0` | https://github.com/gfx-rs/wgpu |
| `taffy` | `0.16.1` | `MIT` | https://github.com/DioxusLabs/taffy |
| `matrix-sdk` | `0.20.1` | `Apache-2.0` | https://github.com/matrix-org/matrix-rust-sdk |
| `ruma` | `0.18.0` | `MIT` | https://github.com/ruma/ruma |
| `livekit` | `0.13.0` | `Apache-2.0` | https://github.com/livekit/rust-sdks |
| `libwebrtc` | `0.5.0` | `Apache-2.0` | https://github.com/livekit/rust-sdks |
| `webrtc-sys` | `0.4.0` | `Apache-2.0` | https://github.com/livekit/rust-sdks |

Legacy `grid` and `vendor/xattr-compat` have been removed and are no longer present in the dependency graph.

## Vendored and Modified Crates

These crates replace their crates.io releases via `[patch.crates-io]` in the workspace `Cargo.toml`. Each keeps its upstream license; modified files carry `RATRIX PATCH` notices, and each GPUI crate's `RATRIX_PATCH.md` records the exact upstream version and diff.

| Crate | Version | SPDX License | Upstream Repository | Ratrix change |
| :--- | :--- | :--- | :--- | :--- |
| `gpui_renderer_wgpu` | `0.3.0` | `Apache-2.0` | https://github.com/zed-industries/gpui | Linux: Vulkan-first wgpu backend selection, direct video texture upload & idle-expiring pool, deterministic atlas worker join (`vendor/gpui_renderer_wgpu`) |
| `gpui_platform_linux` | `0.3.0` | `Apache-2.0` | https://github.com/zed-industries/gpui | Background `Worker` pool cap, Wayland `xdg_activation_v1` handoff, X11 `WM_CLASS`, and tray `WgpuContext` release (`vendor/gpui_platform_linux`) |
| `webrtc-sys` | `0.4.0` | `Apache-2.0` | https://github.com/livekit/rust-sdks | Lazy CUDA/NVENC/NVDEC, Windows MFT H.264, HW->SW fallback, VA-API RC, 48 kHz APM, NVENC suspend, direct NV12 (`vendor/webrtc-sys`) |
| `webrtc-sys-build` | `0.3.22` | `Apache-2.0` | https://github.com/livekit/rust-sdks | Linux: isolates `libwebrtc.a` PipeWire stubs from system `libpipewire-0.3` (`vendor/webrtc-sys-build`) |

## Transitive `MPL-2.0` / `MPL-2.0+` Dependencies

Under the Mozilla Public License 2.0, modifications to MPL-licensed files remain subject to `MPL-2.0` and their upstream source remains accessible. The following transitive `MPL-2.0` / `MPL-2.0+` crates are present in the locked dependency graph (`1,042` resolved packages):

| Crate | Version | SPDX License | Upstream Repository |
| :--- | :--- | :--- | :--- |
| `as_variant` | `1.3.0` | `MPL-2.0` | https://github.com/jplatte/as_variant |
| `cbindgen` | `0.28.0` | `MPL-2.0` | https://github.com/mozilla/cbindgen |
| `dwrote` | `0.11.5` | `MPL-2.0` | https://github.com/servo/dwrote-rs |
| `eyeball` | `0.8.8` | `MPL-2.0` | https://github.com/jplatte/eyeball |
| `eyeball-im` | `0.9.1` | `MPL-2.0` | https://codeberg.org/jplatte/eyeball |
| `imbl` | `7.1.0` | `MPL-2.0+` | https://github.com/jneem/imbl |
| `imbl-sized-chunks` | `0.2.0` | `MPL-2.0+` | https://github.com/jneem/imbl-sized-chunks |
| `option-ext` | `0.2.0` | `MPL-2.0` | https://github.com/soc/option-ext.git |
| `readlock` | `0.1.11` | `MPL-2.0` | https://codeberg.org/jplatte/readlock |
| `readlock-tokio` | `0.1.6` | `MPL-2.0` | https://codeberg.org/jplatte/readlock |

## Permissive Workspace Dependencies

All other third-party crates in the locked dependency tree use permissive licenses (or permissive options of dual-licensed expressions), primarily `MIT`, `Apache-2.0`, `MIT OR Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`, `CC0-1.0`, `Unlicense`, `CDLA-Permissive-2.0`, `BSL-1.0`, `0BSD`, and `NCSA`. Note that `glib` (`0.18.5`, `MIT`) appears in `Cargo.lock` solely as an unactivated Linux-conditional dependency inside `tray-icon` (`tray-icon` is only enabled on Windows; Linux uses `ksni`) and is not compiled on Linux or Windows targets. You can inspect the complete machine-readable license inventory at any time with:

```bash
cargo metadata --format-version 1 --locked
```
