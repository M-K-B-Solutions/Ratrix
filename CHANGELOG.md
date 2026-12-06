# Changelog

All notable changes to Ratrix are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.1.1] - 2026-12-06

Direct Messages, Spaces management, unjoined room discovery, and UI flow polish.

### Added
- **Direct Messages, User Search & Pending Invites:**
  - Directory user search (`CoreCommand::SearchUsers`) and direct `@user:server` DM creation (`CoreCommand::StartDirectMessage`) that reuses existing joined 1:1 DMs before creating a new encrypted DM.
  - Monochrome `New Direct Message · Add Friend` modal triggered from `+` next to `DIRECT MESSAGES`.
  - `PENDING INVITES` sidebar section with `[ACCEPT]` / `[DECLINE]` controls and DM bucket attention-dot propagation.
- **Spaces Creation, Customization & Unjoined Room Discovery:**
  - Create Space modal (name, optional topic, optional `@user:server` invites) triggered from a bottom-pinned `+` tile in the scrollable Space rail.
  - Customize Space modal (`[*]` next to real Space titles): edit name and topic, upload Space avatars via native OS file picker (`cx.prompt_for_paths`) with off-thread PNG/JPEG/WebP magic-byte & 8 MiB validation, manage Space child rooms (`m.space.child` `[ADD]` / `[REMOVE]`), and two-step `[LEAVE SPACE]` confirmation.
  - Unjoined (including previously left) Space text and voice room discovery via zero-network local `m.space.child` / `RoomState::Left` previews and 30s-cached Matrix Space Hierarchy queries with silent fallback, rendered in Layout A and Layout B with one-click `[JOIN]` routing (`via`).

### Changed
- **Startup Flow, Leaving Rooms/DMs & UI Polish:**
  - Default-to-DM startup (`SYNTHETIC_DM_SPACE_ID` always at index `0`) with a clean empty chat pane (`NO CONVERSATION SELECTED`, composer hidden) until a conversation is selected.
  - Dismissible monochrome bottom-right loading toast anchored above the composer/call strip across Layouts A, B, and C, with `×` early dismiss, automatic re-trigger on new actions, and auto-hide on completion/error.
  - Two-step `[LEAVE]` -> `[CONFIRM LEAVE]` / `[CANCEL]` controls for DMs and rooms in both the top-right room header and a root-level viewport-clamped sidebar right-click context menu (no inline row buttons), backed by optimistic removal and stale Sliding Sync suppression.
  - Sidebar cleanup: moved room creation out of the top header to `+` on the `ROOMS` section header with Element-aligned `ROOMS` terminology.

## [0.1.0-beta] - 2026-12-04

First public beta release of Ratrix — a pure-Rust, monochrome Matrix & MatrixRTC desktop client built with GPUI.

### Added
- **Core Matrix Messaging & E2EE (`ratrix-core`):**
  - Sliding Sync client via `matrix-sdk` (`0.19`) with `vodozemac` Olm/Megolm end-to-end encryption.
  - OAuth 2.0 / MAS loopback PKCE login and legacy Matrix username/password authentication.
  - SAS emoji/decimal device verification, cross-signing state indicators (`[E2EE: VERIFIED]` / `[E2EE: UNVERIFIED]`), and recovery-key restore.
  - Matrix Spaces and room tree, DMs, threads, replies, reactions, message edits/redactions, typing notices, and encrypted file/image attachments.
  - MSC2545 / Matrix v1.19 `m.room.image_pack` custom emojis and stickers with Space inheritance, `:shortcode:` composer autocomplete, inline emoji rendering, picker, and pack manager modal.
- **MatrixRTC Voice, Screenshare & Encrypted Soundboard (`ratrix-rtc`, `ratrix-media`):**
  - MSC4143 / MSC4195 MatrixRTC call signalling (`m.call.member`, MSC4140 delayed leave, `lk-jwt-service` OpenID exchange) over LiveKit (`livekit` `0.12`).
  - Linux Wayland/X11 XDG Desktop Portal ScreenCast + PipeWire video capture and isolated application/system audio (`SCREEN_SHARE_AUDIO` track).
  - Granular encoder rack (`VP8`, `VP9`, `AV1`, `H.264`), resolution presets (`720p`, `1080p`, `1440p`, native), FPS (`15`, `30`, `60`), max bitrate, simulcast toggle, and startup hardware probing (`VA-API`, `NVENC`, software fallback).
  - `Studio / Pure` (48 kHz Opus, AGC/NS bypassed) and `Balanced` voice profiles with VAD, Open Mic, XDG GlobalShortcuts Push-to-Talk, per-participant independent voice/stream volume sliders, and `0 ms` instant Deafen silence.
  - MSC4577 encrypted call soundboard (`m.soundboard.play`) with off-thread audio decoding, lock-free `rtrb` local mixer, `-1.0 dBFS` brickwall peak limiter, per-user mute, and per-sender token-bucket anti-spam rate limiter.
- **Monochrome GPUI Desktop Shell (`ratrix-theme`, `ratrix-ui`, `ratrix`):**
  - 100% pure neutral grayscale dark design system (`12` locked `R == G == B` tokens, `0px` corners, zero blur/gradients/soft shadows).
  - Three runtime-switchable layouts: Layout A (3-pane split), Layout B (voice-first stage + collapsible chat drawer), and Layout C (zero-sidebar command-first + `Ctrl+K` quick jump).
  - Linux user-local installer (`assets/linux/install.sh`), XDG `.desktop` entry (`dev.ratrix.Ratrix.desktop`), and monochrome system tray icon.
  - Linux `/proc` & `smaps` profiler (`scripts/perf_profile.py`) and offline UI showcase (`cargo run -p ratrix-ui --example showcase`).

### Security & Hardening
- Per-participant AES-GCM LiveKit media E2EE with automatic `mod 16` RTP `FrameCryptor` key-index ratcheting on peer departure.
- Strict Olm `sender_device` and `m.call.member` call-key validation plus `https://`-only non-loopback focus/SFU URL enforcement.
- Fail-closed rejection (`UnencryptedInEncryptedCall`) of unencrypted MSC4577 soundboard payloads in encrypted calls.
- Two-tier `SplitMediaCache` separating public LRU reusable assets from private room media (`EncryptedAtRest` via OS keyring or `RamOnly` zero-disk volatile LRU).
- `SessionEnvelopeV2` persistence encrypted with `StoreCipher` (`XChaCha20-Poly1305` + `200,000`-iteration `PBKDF2-HMAC-SHA256`), written atomically with `0600` permissions and `fsync`.
- Redacted `Debug` implementations for tokens, keys, and credentials; `unsafe_code = "forbid"` enforced across the workspace outside `ratrix-media`.
- Patched `webrtc-sys-build` to sanitize weak PipeWire stub symbols so Linux binaries dynamically link system `libpipewire-0.3.so.0` (`U pw_init`).

### Verified Platforms
- **Linux (Wayland/X11 + PipeWire):** Tested and verified (`~162 MB` idle RSS, `~413 MB` peak 1080p screenshare RSS, `~254 MB` post-call reclaimed RSS, `7 ms` screenshare teardown, `0` leaked PipeWire nodes).

### Known Limitations & Post-Beta Roadmap
- **Windows:** Windows (`WGC + WASAPI`) support has **not been tested yet** and is not included in `v0.1.0-beta` release artifacts; tested Windows builds are planned post-beta.
- **Packaging:** Arch Linux AUR (`ratrix-bin`) packaging is planned post-beta.
- **Audit Status:** `v0.1.0-beta` has not undergone a formal third-party cryptographic audit (see [SECURITY.md](SECURITY.md)).
