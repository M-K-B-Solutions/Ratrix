---
trigger: model_decision
description: "Apply whenever editing capture pipelines, video/audio frames, RTC transports, host bridges, hardware probes, GPUI video viewports, or scripts/perf_profile.py."
---

# Ratrix Performance & Memory Reclamation Rules

## 1. Zero Multi-MB Hot-Path Clones & Redundant Sweeps
- Share large raw video payloads via `Arc<Vec<u8>>` (`RawVideoFrame`) so fan-out tees clone an O(1) refcount, and preserve unique-owner zero-copy unwrap (`Arc::try_unwrap`) in `into_bytes()`.
- Never add per-pixel CPU sweeps (e.g., `BGRx` alpha fixups) on capture threads when downstream consumers (`libyuv::argb_to_i420`, `VideoViewport`) already ignore or normalize that byte.
- Always dequeue PipeWire buffers and apply FPS gating *before* allocating or copying pixel buffers, dropping rejected buffers immediately so the compositor pool never stalls.

## 2. Strict Local Preview vs. LiveKit Broadcast Isolation
- Cap local screenshare preview to `<= 15 FPS` in the tee and `<= 1024×576` (aspect-preserving, even YUV dimensions) in `ratrix/src/rtc_host.rs` before handing frames to `VideoViewport`.
- Never retain `last_raw_frame` / `suspended_raw_frame` on `VideoViewport` for local preview streams.
- Local preview throttling, downscaling, or toggling MUST NEVER throttle, downscale, drop, or alter the published LiveKit broadcast stream (`encode_tx`, configured resolution, FPS, bitrate, codec, or fixed-deadline pacing).

## 3. Bounded `malloc_trim(0)` Heap Reclamation Policy
- On Linux glibc, reclaim arena pages exclusively through `ratrix_media::reclaim_os_heap_memory()` (`malloc_trim(0)`), invoked strictly off-RT via `tokio::task::spawn_blocking` *after* all tee tasks, capture stoppers, sessions, and buffers are dropped at explicit lifecycle boundaries (`StopScreenshare`, `LeaveCall`).
- **Forbidden:** Never add `mimalloc`, `jemalloc`, any custom `#[global_allocator]`, or `mallopt(...)` calls.

## 4. Lazy Audio Streams & Capture Target Discovery
- Never open optional `cpal`/PipeWire audio streams (such as `SoundboardPlaybackHandle`) or probe screen/app-audio capture targets eagerly on app launch or call connect.
- Open optional playback streams lazily off-reactor (`spawn_blocking`) on first actual clip trigger, persisting `deafened`, master volume, and output device changes while unopened, and preserving lock-free `rtrb`, `-1.0 dBFS` peak limiting, and 0 ms Deafen silence.

## 5. Zero Speculative Driver `dlopen`s
- Never probe VA-API on proprietary NVIDIA DRM nodes (`DRIVER=nvidia`); never skip straight to scanning `/dev/dri` when sysfs DRM cards were enumerated, so startup never loads `libEGL` / `libLLVM` or initializes a spurious CUDA context.

## 6. Mandatory `scripts/perf_profile.py` Verification Gates
- Every media/RTC/memory change must pass `python3 scripts/perf_profile.py --self-test`.
- Before releasing performance changes, run `scripts/perf_profile.py --bin ./target/release/ratrix` across a full call + screenshare + preview toggle + Stop Share + Leave Call session and verify:
  - Post-`StopScreenshare` and post-`LeaveCall` (`call_left`) `smaps` snapshots show bounded/reclaimed `Heap / Anonymous Arenas`.
  - Zero OpenH264 framerate-drift warnings (`28.000000` vs `30`), zero lingering PipeWire nodes, and stable baseline-to-final FD counts.
