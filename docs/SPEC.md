# Ratrix — Project Specification (Locked)

**Purpose of this document:** Single source of truth for the Ratrix pure-Rust Matrix communication client. All Phase 0 architectural, platform, licensing, caching, audio/video, and UI/UX decisions are finalized below. Do not reopen locked decisions or drift into generic SaaS/web boilerplate.

---

## 1. Project Vision & Core Philosophy

Build **Ratrix**, an open-source, ultra-low-memory, pure-Rust desktop communication client powered by the Matrix protocol.

- **The Goal:** Replace Discord for private conversations, voice rooms, and high-control screen sharing—keeping Discord's best social/media utilities (granular screenshare controls, custom server emojis, call soundboard) while gaining Matrix's end-to-end encryption (E2EE) and self-hostable privacy.
- **The Architecture Boundary ("Cherry on Top"):**
  - **Reuse** the audited Matrix Rust core for networking, Sliding Sync, cryptography (`vodozemac`), and WebRTC/LiveKit call plumbing. Never roll custom cryptography or rewrite Matrix protocol types from scratch.
  - **Build** everything above the core from scratch: original UI/UX, pure monochrome design system, deterministic application state management, OS screen/audio capture glue, hardware GPU/encoder probing, media controls, split cache, and a comprehensive test suite.
- **Developer Ownership Rule:** The developer must understand every part of the application and maintain all tests. Work in small, testable vertical slices. Explain the shape of new structs, traits, and channels before writing code. Avoid black-box code dumps, bloated abstractions, and unnecessary dependencies.
- **Not a Discord Clone:** Match functional utility, not Discord's visual chrome or Electron bloat.

---

## 2. Platform, Performance & Licensing Constraints

- **Language & Binary:** Pure Rust, single native binary (`ratrix`). Zero Electron, Tauri, Chromium, WebView, or HTML/CSS overhead.
- **License:** Dual **`MIT OR Apache-2.0`** across the entire workspace. Never introduce GPL/AGPL-only crates. This keeps all royalty-free codecs (`VP8`, `VP9`, `AV1`), native GPU hardware encoders (`VA-API`, `NVENC`, Windows Media Foundation), and Cisco's `OpenH264` fallback legally compatible.
- **Target Desktop Platforms (STRICT):**
  - **Primary:** Linux (Wayland + PipeWire).
  - **Secondary:** Windows (Windows Graphics Capture + WASAPI).
  - **Explicit Exclusion:** **NO macOS support.** Do not write `#[cfg(target_os = "macos")]` branches, macOS crates, or ScreenCaptureKit/CoreAudio stubs.
- **Resource Target:** Minimal idle RAM (tens of megabytes, not hundreds), near-zero idle CPU/GPU usage during text chat, bounded async channels, and low-overhead media pipelines.
- **Tokio / GPUI Concurrency Boundary:** GPUI runs on its own foreground executor. All `matrix-sdk`, `matrix-rust-rtc`, SQLite, cache I/O, and networking MUST run on a dedicated background Tokio runtime communicating with `ratrix-ui` exclusively via bounded async channels (`flume` or `tokio::sync::mpsc`). Never block the GPUI foreground thread.

---

## 3. Core Technical Stack

| Layer | Crate / Standard | Responsibility | Build vs. Reuse |
| :--- | :--- | :--- | :--- |
| **Messaging, Spaces & E2EE** | `matrix-sdk` + `vodozemac` | Single-account auth, Sliding Sync, Spaces/rooms, encrypted SQLite cache, offline send queues, Olm/Megolm E2EE, SAS/cross-signing verification | Reuse (wrap behind clean traits for unit testing) |
| **Voice, Video & Screenshare** | `matrix-sdk` + `livekit` + `cpal` (`MIT OR Apache-2.0`) | MSC4143 call membership signalling, MSC4140 delayed leave, `vodozemac` Olm `to_device` key exchange, `lk-jwt-service` OpenID token exchange, MSC4195 LiveKit SFU transport, per-participant AES-GCM frame/data E2EE, `cpal` local audio I/O (replacing AGPL-3.0 `matrix-rust-rtc`) | Reuse (`matrix-sdk` + `livekit`) & Build (`ratrix-rtc` traits/actor/mixer) |
| **OS Screen, Audio & Hardware** | Linux: `ashpd` (XDG Portal) + `pipewire`<br>Windows: WGC + WASAPI + Win32 Hotkeys | Raw monitor/window video capture, isolated app/system audio capture, optional global Push-to-Talk, GPU & hardware encoder probing | Build |
| **UI Layer (Pure Rust)** | Raw `gpui` (pinned exact version in `Cargo.toml`) | GPU-accelerated native desktop UI with 100% custom pure-monochrome styling (no `gpui-kit`, no pre-styled theme packs) | Build from 0 |
| **Video Playback Bridge** | Isolated `VideoViewport` GPUI element (`yuvutils-rs` SIMD in Phase 3a; native GPU surface upgrade in Phase 3b) | Decode incoming `NV12`/`I420` 60 FPS WebRTC frames cleanly behind a single swappable UI abstraction | Build |

---

## 4. Must-Have Feature Specifications

### 4.1 Core Chat, Spaces, Auth & Privacy
- **Single-Account Auth:** Standard homeserver URL + username + password login via `matrix-sdk` with encrypted local SQLite session persistence.
- **Messaging & Spaces:** Matrix Spaces and child rooms (text + voice), DMs, threads, replies, reactions, and encrypted file/image attachments.
- **Honest E2EE Verification:** Full device cross-signing and SAS emoji/decimal verification flow with explicit, unambiguous monospace status indicators (`[E2EE: VERIFIED]`, `[E2EE: UNVERIFIED]`). Never hide or obscure encryption state.
- **Self-Host Friendly:** Designed to pair cleanly with a self-hosted Synapse + LiveKit stack so metadata remains under user control.

### 4.2 Split Local Media Cache Policy (Option 3 — Locked)
All downloaded `mxc://` media is strictly split into two security tiers:
1. **Public / Reusable Assets** (MSC2545 custom emojis, stickers, MSC4577 soundboard clips):
   - Stored in a plain hashed LRU disk cache with a user-configurable size cap (e.g., 250 MB) for instant rendering and playback.
2. **Private Room Media** (encrypted room photos, videos, file attachments):
   - **Default Mode (Encrypted at Rest):** Encrypted locally on disk using a key stored in the OS keyring (`secret-service` / `kwallet` on Linux; Windows Credential Manager on Windows) and decrypted only in memory when displayed.
   - **Optional RAM-Only Mode (Settings Toggle):** Keeps decrypted private media strictly in volatile memory with zero disk writes, wiping all allocations immediately on room eviction or app exit.

### 4.3 Dynamic GPU & Hardware Encoder Selection
- **Startup Hardware Probing:** Probe all available GPUs (identifying iGPU vs. dGPU) and query locally supported `livekit` video encoder backends (`VA-API`, `NVENC`, Windows Media Foundation, and CPU Software fallback).
- **Conditional First-Launch Prompt:** Shown **ONLY if both an iGPU and a dGPU are detected** on the user's system (skipped automatically on single-GPU machines).
- **Always Editable in Settings (`Settings → Graphics & Encoding`):**
  - **UI Renderer GPU:** Choose between iGPU (*Recommended for gaming — keeps dedicated GPU VRAM and clocks completely untouched*) and Dedicated GPU (*Extra headroom for multi-monitor high-refresh setups*), with a clear inline description.
  - **Screenshare Encoder:** Dynamically lists **only** encoders actually available on the host hardware (e.g., Intel/AMD VA-API on iGPU, NVIDIA NVENC on dGPU, Windows Media Foundation, or Software fallback) with an inline notice explaining the FPS/VRAM vs. codec quality trade-off while choosing.

### 4.4 Zam-Grade Voice & Granular Screenshare Controls
- **Pure Voice Pipeline (Zam-Style Audio Fidelity):**
  - **Voice Profile Selector (`Settings → Audio`):**
    - `Studio / Pure` *(Default)*: 48 kHz fullband high-bitrate Opus (`64–96 kbps`), WebRTC Auto Gain Control (AGC) and aggressive Noise Suppression (NS) bypassed so clean microphones sound natural and uncompressed.
    - `Balanced Call`: Enables WebRTC Acoustic Echo Cancellation (AEC) and light NS for speaker users or noisy environments.
  - **Input Modes:** Switchable between **Voice Activity Detection (VAD)** (with live RMS threshold meter), **Open Mic**, and optional **Push-to-Talk (PTT)** (wired via Linux Wayland XDG `GlobalShortcuts` portal and Windows global hotkeys so PTT works while unfocused).
- **Video Encoder Controls (LiveKit `TrackPublishOptions` / `VideoEncoding`):**
  - Codec selection: `H.264`, `VP8`, `VP9`, `AV1`.
  - Resolution presets & custom scaling: `720p`, `1080p`, `1440p`, native source.
  - Frame rate selector: `15`, `30`, `60` FPS.
  - Max bitrate control (`max_bitrate` slider/input) and simulcast toggle.
- **Independent Audio Routing:**
  - Publish captured application/system audio as a separate `SCREEN_SHARE_AUDIO` track alongside the user's microphone track.
  - Listeners get independent local volume sliders and mute toggles for each participant's voice vs. stream audio.
- **Live Call & Stream Telemetry HUD:**
  - Real-time compact monospace HUD displaying active codec, resolution, FPS, bitrate, RTT/ping, packet loss, and E2EE lock status.
- **48 kHz Harmonic Call & UI Cue Sounds:**
  - Synthesized 48 kHz stereo cues (participant join/leave with burst suppression, mute/unmute, deafen/undeafen, and incoming/outgoing ringtones) mixed wait-free into the active call playback stream (`LocalCueMixer`) during calls and played via a reusable, hardware-drained `OneShotCueController` + `LocalCueMixer` out of call, configured under `Settings → Audio`.
- **DM Ringing & Call History (MSC4075 + MSC4310):**
  - MatrixRTC DM call ringing with `org.matrix.msc4310.rtc.decline` round-trip, OS notifications when unfocused or in tray, 3-tier DM hop-to-top sorting (`INCOMING CALL` → active call → recency), and monochrome `MISSED CALL` / `CALL DECLINED` / `CALL ENDED` timeline cards with `[CALL BACK]`.
- **Permission-Gated Group Call Moderation:**
  - Room v12+-aware `[MUTE IN CALL]` / `[UNMUTE IN CALL]` (with distinct `MOD MUTED` / `SERVER MUTED` indicators) and call-only `[DISCONNECT]` implemented via MatrixRTC `call.member` state-event redaction (preserving room membership and never kicking or permanently demoting power levels). Call moderation controls are excluded in 1:1 DMs.
- **Crashed-Client Call Zombie Cleanup:**
  - MSC4140 delayed-leave (`15 s` delay, `5 s` heartbeat), `120 s` fallback TTL with `60 s` renewal on non-MSC4140 servers (single-shot earliest-expiry timer), startup/reconnect self-zombie sweep for stale `(local_user_id, local_device_id)` events, `1.5 s` bounded leave/shutdown retraction flush, LiveKit `ParticipantDisconnected` suppression, and 1-click moderator `[DISCONNECT]` on signaling-only sidebar zombie rows.
- **`v0.5.x` Core Architecture Additions:**
  - **Dual-App Screenshare (`dual_compositor.rs`):** Zero-allocation 60 Hz streamer-side compositor (`SideBySide`, `TopBottom`, `FocusSide`, `PictureInPicture`, swap/solo) outputting a single MatrixRTC/LiveKit video track alongside single multi-stream Wayland XDG picker and independent X11/WGC capture.
  - **Per-App Selective Audio & Hotkeys (`hotkeys.rs`, `keybindings.rs`):** Live-switchable Include/Exclude desktop audio capture (PipeWire multi-node on Linux, WASAPI multi-PID loopback on Windows) and 12 configurable in-app actions with opt-in global shortcuts (Wayland `GlobalShortcuts`, X11 `XGrabKey`, Windows `RegisterHotKey`).
  - **History Backfill, Key-Backup Throttling & Extras (`pagination.rs`, `whats_new.rs`):** Persisted `/messages` `end` cursors with `/context` fallback and bounded empty-page skipping; `BackupDownloadStrategy::Manual` coordinated via `BackupKeyFetchCoordinator`; Matrix profile status (`dev.ratrix.presence`), message forwarding, `/publicRooms` directory, passphrase-encrypted E2EE room key export/import, stream zoom/pan HUD (`stream_zoom.rs`), and embedded OS-aware `assets/whats_new.json` modal.
  - **Hardware GPU Selection:** 3-tier adapter preference (Hardware Vulkan -> Hardware GL/DX12 -> software fallback) in vendored `gpui_renderer_wgpu`, NVIDIA-only Linux `VK_DRIVER_FILES` pinning in `startup_env.rs`, and active renderer telemetry in `Settings → Graphics`.
  - **External Theme Overrides (`crates/ratrix-theme/src/runtime.rs`, `crates/ratrix/src/desktop/theme_watcher.rs`, `v0.5.2`):** Locked monochrome defaults remain untouched with zero overhead when absent. Optional live palette overrides load from `$RATRIX_THEME_FILE`, `$XDG_CONFIG_HOME/ratrix/colors.toml` (Linux), or `%APPDATA%\ratrix\colors.toml` (Windows) into lock-free atomic slots, enforcing `<= 64 KiB` regular UTF-8 files, WCAG contrast auto-derivation, immediate revert on removal, and complete watcher pause (zero timer wakeups / syscalls) while hidden to tray. See `docs/THEMING.md`.

### 4.5 Custom Emojis & Stickers (Matrix v1.19 / MSC2545)
- Parse and render `m.room.image_pack` state events mapping shortcodes (`[a-zA-Z0-9-_]+`) to `mxc://` media URIs with `"usage": ["emoticon"]` or `["sticker"]`.
- Support Space-level image pack inheritance (packs attached to a Space automatically apply to child rooms with deterministic override precedence).
- Include `:shortcode:` inline autocomplete in the message composer, inline custom emoji rendering in the chat feed, a sharp monochrome emoji/sticker picker, and a pack manager UI.

### 4.6 Call Soundboard (MSC4577 — Interoperable with Zam)
- **Transport:** Send small UTF-8 JSON payloads over a reliable LiveKit data channel on topic `m.soundboard.play`:
  ```json
  {"url": "mxc://homeserver.example/media_id", "shortcode": "airhorn"}
  ```
- **Playback Pipeline:** Receiving clients fetch and cache the `mxc://` audio clip via the public LRU cache, then play it through a dedicated local audio mixer.
- **Client Controls:** Dedicated soundboard master volume slider, per-user soundboard mute, peak limiter (anti-earrape), and per-sender token-bucket anti-spam rate limiter.
- **Security & Server Requirements:**
  1. `lk-jwt-service` must issue the `canPublishData` grant.
  2. LiveKit room-level data encryption must be enabled (encrypting data packets, not just media tracks).
  3. **Hard Rule:** Strictly drop and log any unencrypted `m.soundboard.play` payload received inside an encrypted call.

### 4.7 System Behavior & Settings
Dedicated toggles under **`Settings → System`**, each accompanied by a clear inline description of its `ON` vs. `OFF` behavior:
- **Minimize to System Tray on Close:**
  - `OFF`: Closing the window exits Ratrix immediately and frees 100% of RAM/CPU.
  - `ON`: Closing the window hides Ratrix to the system tray so DMs and active voice calls continue running quietly.
- **Desktop Notifications:**
  - `ON`: Sends native Linux/Windows OS notifications for incoming DMs and mentions.
  - `OFF`: Silent unless the window is focused.

---

## 5. UI/UX Specification: Monochrome Dark Technical Neo-Brutalism with Restrained Semantic Accents

### 5.1 Theme Scope (LOCKED)
- **Dark UI ONLY.** Do not build a light theme, accent color picker, or theme switcher.
- **Neutral Grayscale Foundation (`MonoColor`, `R == G == B`) + Scoped Semantic Accents (`SemanticColor`):** True black, true white, and crisp intermediate shades of gray form the entire surface, border, and typography foundation. Color accents are strictly scoped in `ratrix-theme::semantic` to three dark-first functional states only: Green (`OK`), Amber (`WARN`), and Red (`DANGER`). No decorative colors, no blue/slate grays, and no neon fills.
- **External Runtime Override Layer (`docs/THEMING.md`):** While built-in defaults in `ratrix-theme` stay locked monochrome with no in-app theme switcher, `crates/ratrix-theme/src/runtime.rs` provides lock-free atomic override slots driven by an optional external `colors.toml` (`$RATRIX_THEME_FILE` or `<config_dir>/ratrix/colors.toml`). `crates/ratrix/src/desktop/theme_watcher.rs` validates regular UTF-8 files `<= 64 KiB` off the async workers (`spawn_blocking`), hot-reloads live edits while windows are visible, reverts immediately on removal, and pauses cleanly when hidden to tray (`0%` idle CPU).
- All visual tokens must live inside the centralized `ratrix-theme` crate, with unit tests enforcing `r == g && g == b` on every `MonoColor` token.

### 5.2 Centralized Monochrome Design Tokens (`ratrix-theme`)
| Token | Hex | Role |
| :--- | :--- | :--- |
| `BG_VOID` | `#000000` | Deepest canvas, video stage backdrop |
| `BG_BASE` | `#0A0A0A` | Primary window surface, chat feed background |
| `BG_ELEVATED` | `#141414` | Sidebars, composer box, panels, modals |
| `BG_HOVER` | `#1F1F1F` | Subtle structural hover fill |
| `BORDER_SUBTLE` | `#262626` | 1px layout grid seams and structural dividers |
| `BORDER_STRONG` | `#525252` | Focused inputs, active containers, buttons |
| `BORDER_BRIGHT` | `#FFFFFF` | Active selection frames, critical focus borders |
| `TEXT_MUTED` | `#7A7A7A` | Timestamps, secondary metadata, disabled labels |
| `TEXT_SECONDARY` | `#B5B5B5` | Channel names, subtitles, settings descriptions |
| `TEXT_PRIMARY` | `#F2F2F2` | Message body text (crisp without harsh halation) |
| `PURE_WHITE` | `#FFFFFF` | Active inverted surfaces, bold headers, primary focus |
| `INVERT_FG` | `#000000` | Text and icons rendered on `#FFFFFF` inverted surfaces |

### 5.3 Hard Visual Rules (MANDATORY)
1. **Sharp corners only (`0px` default, `2px` max):** BANNED: pills, rounded cards, floating bubble menus.
2. **Zero blur, zero gradients, zero soft drop shadows:** BANNED: glassmorphism, backdrop blur, glow halos, soft ambient shadows.
3. **Crisp borders & mechanical tactile feedback:** Use flat solid fills, `1px–2px` solid structural borders, and optional zero-blur hard offset shadows (`2px 2px 0px #525252` or `#FFFFFF`) on buttons and soundboard pads that physically translate/snap into the offset on press.
4. **Clarity Without Color (Monochrome Hierarchy):** Communicate state unmistakably via:
   - **Hard color inversion** (`#FFFFFF` fill with `#000000` text) for active/selected tabs, rooms, and pressed pads.
   - **Contrast & border weight stepping** (`1px #262626` inactive vs. `2px #FFFFFF` active/focused).
   - **Solid vs. hollow geometric glyphs** and explicit monospace status tags (`[E2EE: VERIFIED]`, `[E2EE: UNVERIFIED]`, `[LIVE]`, `[MUTED]`, `[DEAFENED]`, `[REC]`).
5. **Readability & Ergonomics:**
   - Apply heavy Neo-Brutalist grid chrome to navigation rails, settings panels, the screenshare encoder rack, the emoji picker, and the soundboard pad grid.
   - Keep the active text message feed clean, open, and free of per-message card boxes so long reading sessions stay effortless.
   - **Typography:** Clean geometric grotesque sans-serif for message body copy + strict tabular monospace for timestamps, bitrates, FPS, codecs, E2EE keys, and status bars.

### 5.4 Switchable Window Layouts (`Settings → Layout`)
- **Layout A — Classic 3-Pane Split *(Default)*:** Narrow Space icon rail | Room & Voice channel tree with persistent bottom mic/deafen/settings bar | Wide main chat / call pane.
- **Layout B — Voice-First Stage + Collapsible Chat:** Compact left room rail | Dominant central live screenshare/call stage with top telemetry HUD + bottom encoder rack, soundboard pads, and per-user audio sliders | Collapsible right-side text chat drawer.
- **Layout C — Minimal Zero-Sidebar Command-First:** Razor-thin top monospace status bar + full-width active chat/stage canvas + crisp `Ctrl+K` quick-jump command palette.

---

## 6. Workspace Structure & Engineering Guidelines

```text
ratrix/
├── Cargo.toml                 # Workspace root (license = "MIT OR Apache-2.0")
├── AGENTS.md                  # Always-on Antigravity engineering invariants
├── docs/
│   └── SPEC.md                # This specification
├── crates/
│   ├── ratrix/                # Thin binary composition root (Tokio runtime + flume bridge + GPUI boot)
│   ├── ratrix-core/           # matrix-sdk wrapper, Tokio actor, pure AppState reducers, split cache, MSC2545
│   ├── ratrix-rtc/            # MatrixRTC (MSC4143/MSC4195) wrapper, LiveKit E2EE, voice profiles, MSC4577 soundboard
│   ├── ratrix-media/          # Linux (PipeWire/Portal) + Windows (WGC/WASAPI) capture, GPU probe, audio mixer
│   ├── ratrix-theme/          # Dark monochrome foundation + scoped semantic accent tokens & typography
│   └── ratrix-ui/             # Raw GPUI views, Layouts A/B/C, VideoViewport, encoder rack, soundboard
└── tests/                     # Integration and link-regression tests
```

### Testing & Ownership Standards
- Decouple pure logic (`AppState` reducers, MSC2545 shortcode inheritance resolver, split cache policy, encoder capability filter, MSC4577 payload validator/rate-limiter) from UI rendering and network/OS I/O.
- Ship unit tests alongside every pure logic module.
- Gate every vertical slice on `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`.

---

## 7. Phased Implementation Roadmap

- **Phase 0 — Workspace Skeleton, Pure Monochrome Tokens & GPUI Shell:**
  Initialize the `ratrix` Cargo workspace (`MIT OR Apache-2.0`), `ratrix-theme` grayscale tokens + invariant unit tests, and a runnable raw GPUI window rendering Layout A by default with working runtime Settings switching between Layouts A, B, and C plus System toggle stubs. Zero Matrix/RTC logic yet.
- **Phase 1 — Core Chat, Spaces & E2EE:**
  Implement `ratrix-core` (`matrix-sdk` single-account login, encrypted SQLite persistence, Sliding Sync, Spaces/rooms, pure `AppState` reducers, background Tokio actor over bounded channels), wire into `ratrix-ui` across Layouts A/B/C (including `Ctrl+K`, virtualized feed, SAS E2EE verification UI, and working Tray/Notifications settings), and verify with unit and integration tests.
- **Phase 2 — Split Media Cache (Option 3) & Custom Emojis/Stickers (MSC2545):**
  Implement the two-tier media cache (plain LRU disk cache for emojis/stickers/soundboard; OS-keyring-encrypted disk cache + RAM-only toggle for private room media), MSC2545 `m.room.image_pack` parser with Space inheritance, `:shortcode:` composer autocomplete, inline emoji rendering, and monochrome picker/pack manager.
- **Phase 3 — Voice, Hardware GPU/Encoder Selection & Zam-Grade Screenshare:**
  Build `ratrix-media` (Linux Wayland/PipeWire/XDG Portal first, Windows WGC/WASAPI second, `HardwareProbe` for dual-GPU detection & encoder availability, optional global PTT), `ratrix-rtc` (`StudioPure`/`Balanced` voice profiles, MSC4143/MSC4195 `matrix-sdk` + `livekit` per-participant E2EE, separate `SCREEN_SHARE_AUDIO` track, full encoder controls, 1 Hz telemetry), and `ratrix-ui` (`VideoViewport`, Call Stage, telemetry HUD, Encoder Rack, per-user audio sliders, conditional dual-GPU first-launch modal, and Graphics/Audio settings).
- **Phase 4 — Encrypted Soundboard (MSC4577) & Release Hardening:**
  Enable LiveKit room-level data encryption, implement `m.soundboard.play` with strict rejection of unencrypted packets in encrypted calls, build the local soundboard mixer with peak limiter + anti-spam rate limiter and tactile monochrome pad grid, profile idle RAM/CPU, and harden Linux/Windows release builds.

---

## 8. Agent Execution Rules

1. Follow `AGENTS.md` and `.agents/rules/*.md` strictly on every turn.
2. Never ask to reopen locked decisions (UI crate, monochrome dark-only palette, Linux+Windows scope, dual license, Option 3 split cache, default Layout A with runtime switching).
3. Explain newly introduced structs, traits, and async channel boundaries concisely before coding each vertical slice.
4. Run `/verify-slice` before marking any vertical slice complete.
