---
trigger: model_decision
description: "Apply whenever writing Matrix sync, E2EE, media cache, LiveKit RTC, screen/audio capture, GPU encoder selection, or MSC2545/MSC4577 code in ratrix-core, ratrix-rtc, or ratrix-media."
---

# Ratrix Protocol, Media & Hardware Rules

## Core & Auth
- Single-account login via homeserver URL + username + password using `matrix-sdk` + encrypted SQLite state store.
- Wrap `matrix-sdk` and `matrix-rust-rtc` behind traits so state logic is unit-testable without a live server.

## Split Media Cache Policy (Option 3)
- **Public/reusable assets** (MSC2545 custom emojis, stickers, MSC4577 soundboard audio): Plain hashed LRU disk cache with configurable size cap.
- **Private room images & attachments:** Encrypted at rest on disk using a local key stored in the OS keyring (`secret-service`/`kwallet` on Linux, Credential Manager on Windows), plus a Settings toggle for **RAM-only mode** (wiped immediately on exit).

## GPU & Hardware Encoder Selection
- Probe available GPUs and `livekit` encoder backends at startup.
- **First-launch prompt ONLY when both an iGPU and dGPU are detected** (always editable later in Settings → Graphics & Encoding):
  - UI Renderer GPU selector (with clear description of gaming VRAM/clock impact on dGPU vs iGPU).
  - Screenshare Encoder selector listing ONLY hardware/software encoders actually supported by the host (`VA-API`, `NVENC`, Windows Media Foundation, Software fallback) with an inline trade-off notice.

## Voice, Screenshare & Soundboard
- **Zam-grade Voice Profiles:** Default to `Studio / Pure` (48 kHz fullband high-bitrate Opus, WebRTC AGC/NS bypassed); offer `Balanced` (AEC + light NS). Support VAD, Open Mic, and optional Push-to-Talk (Linux Wayland XDG `GlobalShortcuts` portal + Windows hotkey).
- **Screenshare:** Separate `SCREEN_SHARE_AUDIO` track from mic track; per-participant independent voice and stream volume sliders; live monospace telemetry HUD (codec, res, FPS, bitrate, RTT, loss, E2EE status).
- **MSC4577 Soundboard:** Reliable LiveKit data channel topic `m.soundboard.play`; enable LiveKit room-level data encryption and strictly reject unencrypted soundboard payloads inside encrypted calls. Include master volume, per-user mute, peak limiter, and anti-spam rate limiter.
