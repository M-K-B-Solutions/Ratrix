# Changelog

All notable changes to Ratrix are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [0.3.0] - 2026-12-13

Dependency & security modernization, interactive E2EE verification & recovery, Space management, screenshare system audio, per-stream participant mixer, composer power features, `Ctrl+K` quick switcher, and live local test stack.

### Dependencies & Security
- Upgraded core dependencies to `livekit 0.13.0`, `matrix-sdk 0.20.0`, `ruma 0.18.0`, `gpui 0.3.0`, and `taffy 0.16.1`.
- Eliminated `grid` (`CVE-2026-42199`) and removed `vendor/xattr-compat` from the dependency graph.

### Added
- **E2EE Verification & Recovery:** Interactive SAS emoji/decimal verification modal, `Security` settings panel, 4S key recovery/reset flows, and strict cross-signing own-device verification status reporting.
- **Space Management:** Space settings modal, MSC1772 lexicographical channel ordering, unified `CHANNELS` sidebar ordering, and pinned active Space on channel creation.
- **Screenshare System Audio:** PipeWire sink-monitor / WASAPI loopback capture published to LiveKit `ScreenshareAudio` (`48 kHz` stereo with AEC/NS/AGC disabled), pre-share and live mid-share toggles, remote `[AUDIO]` badges, and zero-leak PipeWire node teardown.
- **Per-User & Per-Stream Volume Mixer:** Lock-free `0%–200%` saturating gain and independent local mute for each participant's Voice and Screenshare Audio streams with debounced `prefs.rs` persistence and `ParticipantMixerPopover`.
- **Composer Power Features:** Per-room persistent drafts with `[DRAFT]` badges, `Ctrl+V` clipboard image paste, `ExternalPaths` drag-and-drop attachment staging tray, and `16 kHz` WAV voice-note recording with MSC3245 waveforms.
- **Global Quick Switcher (`Ctrl+K`):** Instant monochrome switcher with `@`/`#`/`!`/`*` prefix filters, deterministic fuzzy ranking, recency history, and safe voice-channel activation.

### Testing & Live Audit
- Added cross-crate `v030_feature_matrix` CI regression suite.
- Added disposable Kiri/Docker/Podman local Matrix (Continuwuity) + LiveKit SFU + MatrixRTC JWT test stack (`scripts/local_test_stack.py`).
- Upgraded `scripts/ratrix_live_audit.py` for `v0.3.0` encoder, screenshare-audio, voice-note, and PipeWire leak checks.

## [0.2.1] - 2026-12-11

Warm Sliding Sync latency improvements, Megolm UTD decryption retry controls, PipeWire/GPUI screenshare teardown & memory reclamation polish, audio device hot-fallback, and live audit tooling upgrades.

### Performance
- **Sliding Sync & Member Cache (`ratrix-core`):** Trimmed initial Sliding Sync batch (`new_growing(20)`, `timeline_limit(15)`), removed global `m.room.pinned_events` from startup `required_state`, added `TopologyBurstThrottle` (`150 ms` trailing coalescing with zero-delay first paint), and added a bounded TTL member display-name cache (`2048` entries).

### Added
- **Megolm UTD Decryption Retry (`ratrix-core`, `ratrix-ui`):** Bounded automatic Megolm UTD key-request retry (`UtdRetryTracker` with `2s -> 8s -> 30s` backoff) and inline monochrome `[RETRY DECRYPTION]` control (`CoreCommand::RetryMessageDecryption`) on UTD timeline rows.

### Fixed
- **Screenshare, GPUI Video & Audio (`ratrix-media`, `ratrix-rtc`, `ratrix-ui`, `ratrix`):**
  - Immediate PipeWire/portal/LiveKit track and staging-buffer teardown on `StopScreenshare` while staying in call.
  - GPUI `RenderImage` sprite-atlas eviction on stream close, `StopScreenshare`, and hidden Call Stage transitions, paired with unified `stop_video_forwarder` cleanup.
  - Automatic audio input/output/soundboard device fallback (`resolve_preferred_or_fallback_device`) and lock-free `cpal` stream error recovery on mid-session disconnects.
  - Defensive teardown on unexpected LiveKit disconnect/rejoin.
  - Timeline scroll-anchor preservation across typing-indicator toggles and reliable unread/search jump indexing.

### Tooling & Release CI
- Upgraded `scripts/ratrix_live_audit.py` with event-driven phase tracking, `--max-sync-secs`, `--share-cycles`, and automated `/proc/<pid>/smaps` + FD leak diffing.
- Simplified `.github/workflows/release.yml` to link GitHub Releases directly to `main/CHANGELOG.md` and the tag compare diff.

## [0.2.0] - 2026-12-07

Discord-style spatial navigation shell, room moderation and settings, live presence and read state, in-room search and pins, notification modes, account management, media utilities, and Linux NVENC hardware encoding.

### Added
- **Layout & Navigation:**
  - Discord-style Layout A spatial shell with a direct `DIRECT MESSAGES` section, nested voice channel participants, a docked `Voice Connected` bar, compact room header with overflow `[...]` menu, and auto-collapsing Call Stage.
- **Room Members & Moderation:**
  - Collapsible right-hand `Members` panel grouped into `ADMINS`, `MODERATORS`, `MEMBERS`, and `INVITED` sections.
  - Inline `[+ INVITE]` action and power-level-gated `Message`, two-step `Kick`, and two-step `Ban` moderation controls.
- **Room Settings Modal:**
  - Room profile editing (name, topic, and off-thread validated avatar upload).
  - Join rule configuration (`Invite Only`, `Space Restricted`, `Public`) and `#alias:server` management (add, remove, set canonical).
  - One-way two-step E2EE activation and two-step Leave Room confirmation.
- **Messaging, Presence & Read State:**
  - Live inbound and debounced outbound typing indicators (`m.typing`).
  - Read receipts (`m.read`) with `Seen by ...` footers, `"NEW MESSAGES"` timeline divider, and `[MARK AS READ]` actions.
  - `@mention` autocomplete (`m.mentions`) with monochrome self-mention highlighting.
- **In-Room Search & Pinned Messages:**
  - Right-hand `Search` drawer (`Ctrl+F`) combining instant local timeline search and server-side fallback with jump-to-event scrolling and flash highlight.
  - `Pinned Messages` (`m.room.pinned_events`) popover and hover `[Pin]` / `[Unpin]` actions.
- **Notifications & Account Management:**
  - Per-room notification modes (`All`, `Mentions Only`, `Muted`) wired to Matrix push rules and desktop notification filtering.
  - `Settings -> Account` sections for Profile editing, Active Sessions/Devices (with masked UIAA password revocation), and Ignored/Blocked Users (`m.ignored_user_list`).
- **Media & Message Utilities:**
  - Native `[SAVE]` attachment export.
  - Inline monochrome audio/voice-note player supporting `WAV`, `FLAC`, `Ogg Opus`, `Ogg Vorbis`, and `MP3`.
  - Hover `Copy Text` and `Copy Permalink` (`https://matrix.to/#/...`) message actions.
- **Hardware Video Encoding:**
  - Linux NVIDIA NVENC hardware encoding support via `CUDA_HOME` `cuda_cudart` headers.

### Fixed
- **DM `403` & Reliability:** Separated pending invites from joined rooms, added outbound DM invite notices, `[RETRY]` / `[DISMISS]` controls on failed messages, and room-scoped error toasts.
- **Audio Device Pickers:** Filtered ALSA virtual plugins from audio device pickers.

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
