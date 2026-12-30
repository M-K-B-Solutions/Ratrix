# Changelog

All notable changes to Ratrix are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.2] - 2026-12-30

Optional live external theming via `colors.toml` with automatic contrast derivation, zero-CPU tray pause, instant monochrome revert, and user-facing theming documentation.

### Added
- **Live External Theme Overrides (`colors.toml`) (`f8af4cd`, `a5ae2ac`, `aaddaab`):** (thanks to [@o-qn](https://github.com/o-qn), PR #7) Added optional runtime palette overrides loaded from `~/.config/ratrix/colors.toml` (Linux), `%APPDATA%\ratrix\colors.toml` (Windows), or `$RATRIX_THEME_FILE` with live hot-reload across main and popout windows, automatic WCAG contrast derivation (including inverted button `inverted_hover_bg` / `inverted_active_bg` states), `64 KiB` regular UTF-8 file validation, instant revert to the locked monochrome default on file removal, and zero-CPU watcher pause while hidden to tray.
- **Theming Guide (`docs/THEMING.md` & `README.md`):** Documented all supported `colors.toml` Material 3 and direct override keys, file paths, automatic contrast behavior, copy-paste examples, safety limits, and revert instructions.

## [0.5.1] - 2026-12-30

Focused quality and polish release adding one-key Quick-Share defaults, sharper zero-allocation dual-app split scaling, Encoder Rack live audio draft staging, decoupled moderator server-mute handling, DM-only call notices, and a stacked `Toggle Screenshare` keybindings row layout.

### Added
- **Direct Quick-Share Keybind & Defaults Modal (`e3d7e69`):** Pressing `Toggle Screenshare` now starts or stops entire-screen sharing directly using persisted `QuickShareDefaults` (Native resolution, `30 fps`, auto resolution-matched bitrate, System Audio ON, best available hardware encoder, multi-monitor default display picker, and persisted Wayland `persist_mode = 2` monitor-only restore token), configurable via **Settings → Keybindings → `[CONFIGURE QUICK SHARE]`**.

### Fixed
- **Dual-App Split Quality & Sharpness (`e3d7e69`):** Replaced nearest-neighbor downscaling in `DualFrameCompositor` with zero-allocation fixed-point bilinear / area-box downscaling and tight-packed 16-aligned dual canvases (`2560x720` Side-by-Side, `2304x896` Focus 70/30, `1360x1520` Top/Bottom) with pixel-area budget preservation in `ratrix-rtc`, eliminating wasted letterbox black bars and aliased text while leaving single-app screenshare untouched.
- **Encoder Rack Live Footer & Draft Audio Staging (`e3d7e69`):** Fixed `[Apply Changes]` overflowing the modal border, staged live audio toggle and app filter edits in the Encoder Rack draft until `[Apply Changes]` is clicked (applying seamlessly without restarting video), and removed the redundant Dual-App `Audio: App A | App B | Both | All Desktop` row.
- **Moderator Server-Mute Decoupling (`693f5a6`):** Decoupled `server_muted` from local `mic_muted` and `mic_muted_before_deafen`, ensured zero outbound mic audio reaches the server while server-muted, fixed unmute power-level calculation (`users_default.max(events_default)`), and preserved the target's exact last local mute state upon server unmute without touching the moderator's local mixer.
- **DM-Only Call Notices (`693f5a6`):** Restricted `"Missed call"`, `"Declined call"`, and call-summary synthesis strictly to 1:1 DMs (eliminating stray notices in group rooms and Space voice channels) and fixed duplicate/replayed/out-of-order call notices across syncs and room switches.
- **Keybindings UI Layout:** Stacked the `Toggle Screenshare` row vertically in **Settings → Keybindings** so description text renders at full width above the action buttons.

## [0.5.0] - 2026-12-29

Major feature and performance release introducing dual-app simultaneous screenshare with a live layout compositor, per-app selective audio sharing, stream zoom and drag-pan, configurable in-app and cross-platform global hotkeys, Matrix server-saved profile status, message forwarding, public room directory, E2EE room key export/import, OS-aware "What's New" popup, hardware-first GPU selection, DM history backfill pagination, startup key-backup `429` storm elimination, and active-room `@` mention scoping.

### Added
- **Dual-App Simultaneous Screenshare & Live Layout Compositor (M5) (`4e11e93`, `7657f44`, `649f92f`):** Zero-allocation 60 Hz streamer-side `DualFrameCompositor` (`SideBySide`, `TopBottom`, `FocusSide` 70/30, `PictureInPicture` 4 corners, `[SWAP]`, `[SOLO A/B]`, `[CHANGE A/B]`) compositing into a single outgoing MatrixRTC/LiveKit video track, single `multiple: true` Wayland XDG ScreenCast picker, independent X11/Windows WGC dual capture, M4 per-app audio pairing, visual layout cards in Encoder Rack, and untouched single-app fast path.
- **Per-App Selective Screenshare Audio Sharing (M4) (`7578ae5`):** Live-switchable `All Desktop Audio (Exclude)` and `Selected Apps Only (Include)` modes in Encoder Rack and mid-stream `CallStage` popover, backed by PipeWire multi-node capture on Linux and WASAPI multi-PID process loopback on Windows with permanent Ratrix/EasyEffects self-exclusion.
- **Configurable In-App & Cross-Platform Global Hotkeys (M3) (`14e040a`, `c855fd6`):** 12 configurable actions with conflict detection and `Settings -> Keybindings` recorder, plus opt-in per-action `[GLOBAL]` background shortcuts via Linux Wayland `org.freedesktop.portal.GlobalShortcuts`, Linux X11 `XGrabKey`, and Windows `RegisterHotKey` (`MOD_NOREPEAT`), 150 ms focus deduplication, zero-listener idle fast path, and tray-hidden call control.
- **Screenshare Viewer Zoom, Drag-Pan & Reset HUD (M2) (`f87f5e2`, `4c1d937`):** Cursor-anchored `100%–400%` scroll-wheel zoom, clamped drag-pan, middle-click/double-click reset, `100%` flash HUD pill, and stream/aspect auto-reset across `CallStage` and `StreamPopout` (with Wayland smooth-scroll and live bounds wiring fixes).
- **Matrix Server-Saved Profile Status & Bottom-Left Switcher (`0a3dfc5`):** `Online`, `Do Not Disturb` (muting desktop notifications and incoming call rings), and `Invisible` persisted to Matrix global account data (`dev.ratrix.presence`) with best-effort `m.presence` / MSC3026, bounded automatic `Offline` publish on exit, and known-only peer status squares.
- **Daily-Driver Matrix Extras (M6) (`2d0d12d`):** Message forwarding (text + decrypt/re-encrypt media), Public Room Directory (`/publicRooms` local and federated search with pagination), and passphrase-encrypted E2EE room key export/import (`SecretString` redaction, 64 MiB cap, Linux `0600` permissions).
- **OS-Aware Plain-Language "What's New" Post-Update Popup (`1da85d9`):** Embedded `assets/whats_new.json` manifest with Linux/Windows filtering, fresh-install suppression, `[WHAT'S NEW]` trigger in `Settings -> General`, and `scripts/validate_packaging.py` verification.

### Fixed
- **Hardware GPU Selection & `lavapipe`/`libLLVM` Elimination (M1) (`00ccad0`):** Enforced 3-tier hardware-first adapter ranking (`Vulkan -> GL/DX12 -> software`), pinned `VK_DRIVER_FILES` on proprietary-NVIDIA-only Linux hosts (cutting idle/call/tray RSS by ~40–73 MB and startup/shutdown latency), added adapter diagnostics logging, and surfaced active `UI RENDERER` + `[SOFTWARE FALLBACK]` badge in `Settings -> Graphics`.
- **DM & Room Message History Backfill Pagination (`e27b869`):** Persisted per-room `/messages` `end` cursors with `/context` fallback, fixed Sliding Sync `has_more_back` hydration, added bounded skipping over non-rendered event pages, prevented `active_room_timeline_cap` from evicting newly backfilled history, blocked synthetic `:call`/`:pin` server lookups, and added short-timeline backfill + `[LOAD OLDER MESSAGES]`.
- **Startup Sync Latency & `429` Room-Key Backup Storm (`7657f44`):** Switched to `BackupDownloadStrategy::Manual`, removed bulk 64-room startup key downloads, added `BackupKeyFetchCoordinator` (singleflight `(room_id, session_id)` dedup, `<= 2` concurrency, 404 negative cache, 429 cooldown), and moved non-critical startup probes off the initial topology path.
- **Active-Room `@` Mention Scoping (`b3d6814`):** Filtered `@` autocomplete, display names, and outbound `m.mentions.user_ids` strictly to `Joined` members of the active room and disabled `@room` in 1:1 DMs.
- **Wayland PipeWire Dual-App Capture & Static-Window Brightness (`7657f44`, `649f92f`):** Connected portal streams via `stream.connect(Direction::Input, Some(node_id), ...)` (never raw `node_id` in `PW_KEY_TARGET_OBJECT`) and kept unchanged damage-driven dual-app windows at 100% brightness instead of dimming/pausing.

## [0.4.16] - 2026-12-29

Fixes MatrixRTC call E2EE `[E2EE: SYNCING]` hangs and mutual silence after 2+ minutes on homeservers without MSC4140 (such as `matrix.org`) and eliminates startup OAuth token refresh storms.

### Fixed
- **Cumulative MatrixRTC `call.member` TTL Renewal & Clock-Skew-Safe Expiry (`6f692bb`):** Preserved `created_ts` while advancing `expires` cumulatively on 60 s fallback renewals so Synapse (`matrix.org`) no longer deduplicates renewal state PUTs and expires live participants at 120 s; aligned clock-skew-safe expiry bounds across `ratrix-rtc` and `ratrix-core` and added `org.matrix.msc4143.rtc.member` to native Sliding Sync `required_state`.
- **Authoritative `Matrix ∪ LiveKit SFU` E2EE Peer Set & Bounded `MissingKey` Recovery (`6f692bb`):** Prevented phantom local key ratchets and `FrameCryptor` desync when Matrix state lags behind connected LiveKit peers (`ensure_known_peer` + unified ratchet-sync helper), re-sent local keys on late SFU connect, and added bounded `3 s / 6 s / 12 s` (max 3 attempts) active-call recovery on the existing 1 Hz telemetry tick to republish expiring `call.member` state and re-sync stuck `MissingKey` peers.
- **Startup OAuth Token Refresh Storm (`6f692bb`):** Added a single bounded pre-fanout `whoami` validation gate on restored sessions carrying a refresh token so expired access tokens trigger one clean refresh before parallel startup requests launch.

## [0.4.15] - 2026-12-27

Crashed-client call zombie elimination with 5-layer MSC4140 delayed-leave, fallback TTL, and startup sweep cleanup; and one-shot cue hardware drain, extended chime release tails, and deafen/loopback cue race fixes.

### Fixed
- **Crashed-Client Call Zombie Elimination (`cb1e9d3`):** Implemented 5-layer zombie cleanup: MSC4140 delayed-leave (`15 s` delay, `5 s` single-owner heartbeat), `120 s` fallback TTL + `60 s` renewal on non-MSC4140 servers with a single-shot earliest-expiry wake-up timer (replacing the 15 s polling loop), startup/reconnect self-zombie sweep for stale `(local_user_id, local_device_id)` events, `1.5 s` bounded in-call leave/shutdown retraction flush (`0 ms` idle overhead), LiveKit `ParticipantDisconnected` ground-truth suppression, and 1-click moderator `[DISCONNECT]` on signaling-only sidebar zombie rows.
- **One-Shot Cue Hardware Drain, Chime Tails & Deafen/Loopback Cue Races (`220c523`):** Routed one-shot cues through a reusable `OneShotCueController` + `LocalCueMixer` with wait-free `callback_count` / `has_active_cues` telemetry (`300 ms` sink warm-up, `250 ms` Linux / `200 ms` Windows post-consumption hardware drain, `300 ms` idle close), bumped chat audio clip `TAIL_DRAIN_DURATION` (`60 -> 250 ms`), extended chime release tails (`UserJoin` 290 ms, `UserLeave` 280 ms, `DeafenOn`/`DeafenOff` 230 ms, `MicMute` 115 ms, `MicUnmute` 130 ms) with `>= 24 ms` digital silence pads, fixed `SetDeafened` to emit a single cue (no duplicate `MicMute`/`MicUnmute`), and unregistered `mic_loopback_session` to prevent `LocalCueProducerSlot` hijack on output device rebinds.

## [0.4.14] - 2026-12-27

48 kHz harmonic call and UI cue sounds with wait-free in-call mixing and audio preferences, MSC4075 + MSC4310 DM ringing with top-of-DM promotion and call history cards, automated 13-phase performance harness with hardened regression gates, major video/GPU/UI/runtime performance optimizations, call-only redaction disconnect and moderation safety fixes, distinct server-mute indicators, sidebar avatar clipping fix, and cross-platform pop-out/fullscreen auto-hide chrome.

### Added
- **48 kHz Harmonic Call & UI Cue Sounds (`2f5e86a`):** Synthesized 48 kHz stereo cues for participant join/leave (with 1.5 s burst suppression and deafen-aware routing), local mute/unmute and deafen/undeafen feedback, modern harmonic incoming/outgoing ringtones, RAII one-shot out-of-call playback, and a monochrome Settings → Audio **Call & UI Sounds** section (`[TEST]` previews, volume, toggles).
- **DM Ringing (MSC4075 + MSC4310), Top-of-DM Promotion & Call History Cards (`e7d058d`, `b47504a`):** Added `org.matrix.msc4310.rtc.decline` round-trip (clearing caller ringback and callee's other devices), OS notifications when unfocused or in tray, hide-to-tray outgoing ringback handoff, 3-tier DM hop-to-top sorting (`INCOMING CALL` → active call → recency), and monochrome `MISSED CALL` / `CALL DECLINED` / `CALL ENDED · MM:SS` timeline cards with `[CALL BACK]`.
- **Automated 13-Phase Performance Harness & Regression Gates (`69ea33b`, `24f5493`, `92a3c4d`, `2b43ee0`, `79f2f9d`):** Added opt-in `RATRIX_PERF_CONTROL_FILE` JSONL bridge, `in_tray` telemetry, smoothed synthetic `1920x1080@60` capture (`MaintainResolution` preservation + live `OutboundRtp` telemetry), `perf_baseline.py --auto` with `closed_to_tray` / `reopened_from_tray` phases and live `vram=` output, generalized backward-compatible `--compare`, per-bucket `Private_Dirty` smaps telemetry (`gpu_drm`, `memfd_shm`, `shared_lib`, `stack`, `binary_other`), and hardened `--fail-on-regression` gates (`pss_mb`, `private_dirty_mb`, `heap_plus_anon_mb`, `closed_to_tray` VRAM teardown, `shared-mapping-noise`, `allocator-split`, and `priv-clean-shift` guards).
- **Distinct Server-Mute Indicators (`c20043c`):** Added dedicated `MOD MUTED` / `SERVER MUTED` indicators (kept visible alongside `DEAF` and styled non-clickable in the muted user's bottom bar) across sidebar voice rows, active call stage chips, audio-only peer cards, participant mixer, and Layout A/B user controls.

### Changed
- **GPU Video Upload & VRAM Teardown (`270489c`, `a7a30d1`, `9c5768c`):** Added a 2-slot ping-pong `MAP_WRITE | COPY_SRC` staging buffer pool (`350 ms` idle TTL + immediate surface/tray purge) in `WgpuAtlas`, `wgpu::MemoryHints::Manual` (`4 MiB` suballocation blocks), generation-preserving dedicated video slot reuse (zero steady-state `create_bind_group` churn), and thrash-free `instance_data` shrink-back — cutting active remote 1080p60 VRAM `-63 MB` (`228 -> 165 MB`), post-share VRAM `-116 to -124 MB` (`160–168 -> 44 MB`), and remote-share CPU `-8.6%` (`34.6% -> 26.0%`) while preserving `0.0 MB` tray VRAM.
- **UI & Runtime CPU Optimization (`5c6e59c`, `a7a30d1`, `9c5768c`):** Added `SidebarRoomListCache`, `RoomCallParticipantsCache`, O(1) `Weak`-pointer `SidebarCacheGate` isolating 1 Hz `rtt_ms` telemetry from cached sidebars, capped Tokio blocking pool (`6` workers, `5 s` keep-alive), and RAII per-room sync coalescing in `ratrix-core`.

### Fixed
- **Wait-Free In-Call Cue Mixing (`96443f9`):** Added a wait-free RT-safe `LocalCueMixer` inside `PlaybackRingReader::fill_output` to mix in-call cues directly into the active call playback stream, eliminating the extra PipeWire/WASAPI stream during calls while keeping out-of-call cues on RAII one-shot playback.
- **Hide-to-Tray Outgoing Ringback Sync (`b47504a`):** Synced shell ringtone state to the coordinator on hide-to-tray so outgoing ringback hands off cleanly.
- **Call-Only `[DISCONNECT]` & Moderation Safety (`161603c`):** Replaced room `kick_user` / permanent power-level demotion on `[DISCONNECT]` with MatrixRTC `call.member` state-event redaction (preserving private/invite-only channel membership, allowing clean rejoin, clearing 4-hour ghost sidebar participants, and hiding call moderation in 1:1 DMs); pre-hydrated room power levels before `JoinCall` to close cold-join/restart server-mute bypasses; cleared Wayland portal restore tokens on `ForceDisconnectCall`; gated `SendCallSummary` to DMs with active membership and send permission.
- **Sidebar Avatar Left-Edge Clipping (`c20043c`):** Replaced unconstrained Unicode `"●"`/`"○"` glyphs with a fixed 6×6 geometric indicator, added `.overflow_hidden()` and tuned small-tile font sizing to `mono_avatar_tile`, added flex/horizontal overflow guards, and aligned compact/regular badge indents (`28 px` / `32 px`).
- **Cross-Platform Pop-Out `[DOCK BACK]` & Fullscreen Chrome Auto-Hide (`c20043c`):** Switched pop-out and fullscreen stream overlays to `window.is_window_hovered()`, throttled mouse-move idle timers (`~2.25 s`, pinned while hovering `[DOCK BACK]`), and `u16` bitmask hover region tracking so controls reliably auto-hide on pointer-leave and inactivity across Wayland, X11, and Windows.

## [0.4.13] - 2026-12-27

DM/Room pinned events hydration and clickable notices, permission-gated voice call moderation with mid-call enforcement, and full `@` mention parity with unified fuzzy people search.

### Added
- **DM/Room Pinned Events & Clickable Notices (`d114e9a`):** Added `m.room.pinned_events` to Sliding Sync `required_state`, added pending/error UX for pin/unpin operations, and rendered clickable `@user pinned a message` timeline notices with scroll/backfill jump.
- **Permission-Gated Voice Call Moderation (`b2f337d`):** Added Room v12+-aware `[MUTE IN CALL]` / `[UNMUTE IN CALL]` and `[DISCONNECT]` controls in call participant menus (voice-channel kick or power-level drop below `call.member`) plus immediate mid-call `ratrix-rtc` enforcement on Leave/Ban, PL drops, and PL recovery.
- **Full `@` Mentions & Unified Fuzzy People Search (`4eaa1fd`, `580e8b8`):** Added instant DM peer seeding, thread `@` autocomplete, `@room` power-level gating, outbound HTML `matrix.to` pills and `m.mentions` on sends/edits, clickable monochrome inbound mention pills with self/`@room` row highlights, and a shared debounced local-fuzzy + `/user_directory/search` people picker across Start DM, Space Invite, and Room Create/Invite (with logout debounce cancellation).

## [0.4.12] - 2026-12-26

Close-to-tray and post-call resource reclamation, in-app Linux standalone & AppImage updater with deferred restart, Space management overhaul, Element-parity moderation and security controls, universal avatar converter and real `mxc://` avatar rendering, and Discord-style active call presence.

### Special Thanks

Huge thanks to [@o-qn](https://github.com/o-qn) for major performance, memory, and close-to-tray resource optimizations shipped in this release (#6).

### Added
- **In-App Linux Standalone & AppImage Updater (`ae1f6fa`, `6c162c1`):** Extended the fail-closed Ed25519 + streaming SHA-256 in-app updater to Linux standalone binaries and AppImages with atomic swap, rollback, automatic pruning of stale `.bak` and older staged update directories, and a zero-error deferred `[RESTART NOW]` button (`PostExitUpdateAction::RelaunchExecutable`) after `_instance_lock` release.
- **Element-Parity Moderation & Permissions (`5c8e4b0`, `b950736`, `082cbfc`):** Added a granular `m.room.power_levels` editor in Room & Space Settings covering core thresholds, room/Space state overrides, Room v12+ creator invariants, synced `call.member` thresholds, role presets with an inline `[CUSTOM]` power-level input (preserved across sync ticks and focus), and an Announcement/Read-Only toggle; added standard Matrix PL Mute/Unmute (`events_default - 1`) with composer gating and `MUTED` badges, bulk Remove Recent Messages (`m.room.redaction`), Revoke Pending Invite, Ignore/Unignore, and a full `BANNED (N)` list + `[UNBAN]` UI (including Space cascade unban).
- **Element-Parity Security & Privacy (`29bd027`):** Added `m.room.history_visibility`, `m.room.guest_access`, `knock` & `knock_restricted` join rules with room-version gating (`v7+` / `v10+`), a moderator Join Requests queue (`[APPROVE]` / `[DENY]` / `[BAN]`) paired with a requester `[ASK TO JOIN]` flow, and an `m.room.server_acl` editor with strict self-lockout protection enforced across UI, Core, and SDK.
- **Universal Avatar Converter & Real Avatar Rendering (`593c4a6`):** Added magic-byte format sniffing (`PNG`, `JPEG`/`JFIF`, `WebP`, `BMP`, `ICO`, `TGA`, `PNM`, `QOI`, `SVG` via `resvg`, plus animated `GIF` and animated `WebP`), Cover/Contain framing, Keep Animation vs. Static Frame toggle, live square/circle previews, automatic size/dimension budgeting (`<= 2 MiB`), Linux portal `file://` URI decoding, GPUI texture cache invalidation, and real `mxc://` avatar rendering across Account/Space/Room Settings, Profile Modal, Sidebar, and Composer/Pack thumbnails.
- **Discord-Style Active Call Presence (`37ed695`, `0798b55`, `b950736`):** Added multi-room MatrixRTC hydration and live sync (`org.matrix.msc3401.call.member`, `m.call.member`, `m.rtc.member`), multi-device deduplication, 15 s idle-free TTL expiry pruning, nested active-call participant rows + live counts under channels (Layouts A/B), Layout C live call chips, and a chat-pane active-call `[JOIN CALL]` banner (keeping Space rail tiles clean).
- **Close-to-Tray Resource Benchmark Harness (`98a1d2c`):** Added `scripts/perf_tray_probe.py` and `scripts/tests/test_perf_tray_probe.py` for repeatable close-to-tray RSS/VRAM/FD regression benchmarking.

### Changed
- **Teardown, Memory & Tray Resource Reclamation (`760f32b`, `762b301`, `d0df768`, PR #6):** Stopped removed `kSendOnly` video send transceivers immediately on unpublish, suspended NVENC on `target_bps == 0` with lazy resume, emitted pooled `NV12Buffer` directly from NVDEC (fixing `VideoFrameBuffer::buffer_type()` discriminant mismatch), released the shared Linux `WgpuContext` when the last window closes to tray while preserving `compositor_gpu` on hybrid laptops, added delayed heap trims (`malloc_trim(0)` and call-safe Windows working-set trimming), and reclaimed post-call, post-share, and stream-watching resources.

### Fixed
- **Space Management Overhaul (`b474209`):** Fixed Sliding Sync required state (`m.room.power_levels`, `m.room.join_rules`, `m.space.parent`), preserved Space members across topology updates, fixed clean `{"via": []}` channel unlinking, wired `restricted` join rules for Space channels, improved Space invite flows, and fixed live `m.space.child` / `m.space.parent` synchronization.
- **Tray Reopen, Attachments & Cross-Feature Stability (`d0df768`, `0798b55`, `b950736`):** Fixed media cache attachment recovery after close-to-tray, pop-out close tracking races, local screenshare preview recovery after close-to-tray -> reopen, and cross-feature interactions across moderation, security, avatar rendering, and active call presence.

## [0.4.11] - 2026-12-25

Windows Media Foundation H.264 hardware encoder and media pipeline hardening, screenshare encode offload with SIMD scaling and remote viewport reporting, post-ring AEC3 alignment with PipeWire 2048-quantum and stereo-fold parity, Windows 10 loopback banner, and pre-redesign modularization.

### Added
- **Windows Media Foundation H.264 Hardware Encoder & Media Pipeline (`4fe04f2`):** Added lazy-loaded (`LoadLibraryA("mfplat.dll")`, zero static `.lib` / vendor DLL links, P08 lazy init preserved) Windows Media Foundation H.264 hardware encoder for Intel QSV & AMD VCN below NVENC priority, with H.264-only reconciliation and exact-match backend selection; wrapped hardware video encoders in `CreateVideoEncoderSoftwareFallbackWrapper(..., false)` for seamless runtime recovery to OpenH264; added VA-API mid-GOP dynamic rate control (`VAEncMiscParameterRateControl` + `VAEncMiscParameterFrameRate`, `reset = 0`) and fixed sequence `time_scale`; raised WebRTC APM internal processing rate to `48000 Hz` with strict FFI buffer/pointer/channel bounds guards.
- **Win10 Loopback Degraded-Audio Banner (`46ee56e`):** Surfaced a persistent degraded-audio banner on Windows 10 `< 20348` full-system loopback fallback.

### Changed
- **Screenshare Encode Offload, SIMD Scaling & Viewport Reporting (`0891d52`):** Moved screenshare color conversion and `NativeVideoSource::capture_frame` off Tokio async workers onto a dedicated `ratrix-screen-encode` OS thread; replaced scalar `downsample_bgra_bilinear` with SIMD `yuv_helper::argb_to_i420` + `I420Buffer::scale`; moved `MonotonicFrameTimestamper` pre-conversion to eliminate conversion-latency BWE jitter; enabled live in-place resolution/FPS updates without capture/track restart; added debounced (300 ms, 64 px quantized) remote viewport dimension/visibility reporting aggregated across main window and pop-out (`adaptive_stream` kept `false`).
- **Post-Ring AEC3 Alignment & PipeWire 2048-Quantum / Stereo-Fold Parity (`46ee56e`):** Moved main playback AEC3 reverse tap into the post-mute hardware callback alongside soundboard with a lock-free dynamic `AecDelayEstimator` feeding `set_stream_delay_ms` (zero `pw_stream_get_time`); raised PipeWire playback chunk cap to `4096` frames with sawtooth-free large-quantum priming; hardened `AppAudioIdentity` re-acquisition across PID changes (Wine/Proton/Electron); brought `SmartStereoToMonoFolder` 0 dB parity to Linux PipeWire capture for single-sided USB interfaces.
- **Pre-Redesign Modularization (`2174768`, `eedd270`):** Zero-behavior-change split of `ratrix-ui` (`updater_bridge.rs`, `shell/`, `layouts/shared/`, `modals/settings_modal/`) and `crates/ratrix/src/rtc_host/` into focused submodules.
- **Dependencies & CI Actions Refresh (`6937e08`):** Refreshed `Cargo.lock` dependencies, aligned direct crates (`dirs 6`, `sha2 0.11`, `base64 0.23`, `getrandom 0.4`, `wasapi 0.28`) dropping duplicate `dirs 5` / `windows-sys 0.48`, and updated GitHub Actions workflow pins.

### Fixed
- **Linux X11/Xvfb Software-Rendering Fallback (`ff5a25f`):** Preferred OpenGL (`llvmpipe`) over software Vulkan (`lavapipe`) when no hardware GPU is present, eliminating blank black frames on older Mesa/Xvfb environments while preserving zero-EGL Vulkan-first selection on hardware GPUs.
- **Windows Test Compilation & Local CI Parity (`65566f3`):** Fixed Windows `--all-targets` test compilation in `rtc_host` and updated `scripts/check-windows.sh` to check `--all-targets` + `ratrix-integration-tests` locally.

## [0.4.10] - 2026-12-25

Image hover action bars and zoomable Image Lightbox, smart read receipts, Space invite search modal, Linux desktop identity / X11 `WM_CLASS` alignment, and voice DSP / auto-VAD / always-on ear protection improvements.

### Added
- **Image Hover Bar & Zoomable Image Lightbox (`33eb3d4`):** Anchored media hover action bars cleanly to the rendered image/sticker width across Layouts A/B/C and Thread Drawer; added full-viewport monochrome Image Lightbox with cursor-anchored scroll zoom (`0.5×–8.0×`), drag pan, reset/`Esc`/backdrop close, zero-latency thumbnail placeholder + cache-first full-res decode outside the thumbnail budget, and full `cx.drop_image` cleanup.
- **Space Invite Search (`e2c0f5e`):** Added `[INVITE PEOPLE]` Space invite modal with instant friend/shared-contact search, deduplication, power-level checks, and manual MXID fallback.

### Changed
- **Smart Read Receipts (`e2c0f5e`):** Gated automatic `m.read` receipts on window focus, visibility, non-fullscreen stage, open chat drawer, and bottom scroll position with deferred flush on visibility restore.
- **Linux Desktop Identity & AppImageHub X11 `WM_CLASS` (`e2c0f5e` + `.desktop`):** Set main-window `app_id = "dev.ratrix.Ratrix"`, emitted `WM_CLASS` on X11 window creation with `xcb_flush`, and aligned `StartupWMClass=dev.ratrix.Ratrix`.
- **Voice DSP, Auto-VAD & Always-On Ear Protection (`8deefc6`):** Reordered capture DSP (`VoiceHighPassFilter` 80 Hz DC/HPF → WebRTC AEC3 → pre-gain RNNoise with neural `vad_prob` & `-12 dB` non-speech floor → gain → `TransientDeclicker` + `EarProtectionLimiter`); added 20 ms onset confirmation + pre-roll + 5 ms smooth fades + default-ON `Auto Sensitivity` mode in `Settings -> Audio`; added always-on per-participant receiver voice ear protection (`-3.0 dBFS` lookahead peak / `-10.0 dBFS` short-term RMS ceiling, leaving screenshare & soundboard audio untouched) and lowered master bus soft ceiling to `-1.0 dBFS`.

## [0.4.9] - 2026-12-25

Windows and Linux video decoding reliability fixes, DM live-refresh and acceptance gate fixes, pop-out screenshare and close-to-tray decoupling with KDE Plasma Wayland activation handoff, and AppImage packaging improvements.

### Fixed
- **Windows & Linux Video Decoding:** Fixed `CUCTX_CUDA_CALL_ERROR` bool-return bug, gated Windows NVDEC/NVENC on actual NVIDIA DXGI GPU presence (preventing stale `nvcuda.dll`/`nvcuvid.dll` black screens on AMD/Intel hosts), gated `NvidiaVideoDecoderFactory::Create()` on runtime CUDA/NVDEC availability, and wrapped hardware H.264 decoders in `VideoDecoderSoftwareFallbackWrapper` (FFmpeg fallback).
- **DM Live-Refresh & Acceptance Gate:** Fixed new DMs failing to appear until restart and composers staying stuck on "Waiting to accept" after peer acceptance; removed stale-cache `m.direct` overwrite, added optimistic direct-room tracking, `$LAZY`/`$ME` Sliding Sync member state, and reactive `m.direct`/`m.room.member` + peer-message self-healing.
- **Pop-Out Screenshare, Close-to-Tray & System Tray:** Decoupled pop-out screenshare lifetime from main-window close-to-tray (tracked by `WindowId`, preserving geometry and preventing double-decode on reopen), made tray left-click always show/focus (never hide), synced dynamic `Show Ratrix` / `Hide to Tray` menu labels on Linux and Windows, and added KDE Plasma Wayland `xdg_activation_v1` token handoff from `ksni`.

### Changed
- **AppImage Packaging:** Bundled `libpipewire-0.3.so.0` and `libasound.so.2` as host-first AppImage fallbacks via `AppRun` and added top-level `# Ratrix` README heading for AppImageHub.

## [0.4.8] - 2026-12-24

Windows runtime-loaded NVIDIA NVENC/NVDEC hardware video support and Linux/Windows build and CI reliability guards.

### Added
- **Windows NVIDIA NVENC/NVDEC hardware video support:** Added a runtime-loaded Win32 dynamic loader (`nvcuda.dll`, `nvcuvid.dll`, `nvEncodeAPI64.dll`) in `webrtc-sys` with zero hard-linked NVIDIA DLL imports so AMD/Intel systems stay 100% compatible, plus Windows release CI CUDA header wiring and PE import verification (`dumpbin /dependents`).

### Fixed
- **Build & CI reliability:** Tracked `CUDA_HOME` and `CUDA_PATH` in `webrtc-sys/build.rs` to prevent stale non-NVENC cache replays, and added a Linux `readelf -d` `DT_NEEDED` guard to prevent accidental hard links to NVIDIA shared libraries (`libcuda`, `libnvidia-encode`, `libnvcuvid`).

## [0.4.7] - 2026-12-24

Windows Inno Setup installer with `AppUserModelID` wiring, fail-closed monochrome in-app signed updater, WinGet and SignPath readiness, and `rustc 1.101.0` Clippy compatibility fixes.

### Added
- **Windows Inno Setup installer & AUMID wiring:** Per-user default (`%LOCALAPPDATA%\Programs\Ratrix`, zero UAC prompt) with optional all-users install, Start Menu / optional Desktop / start-on-login integration, clean Apps & Features uninstaller, `AppUserModelID` toast wiring for installed builds only, accurate installed vs. portable vs. AppImage detection, and `CompanyName` resource parity.
- **Monochrome in-app signed updater (`Settings -> General`):** Fail-closed Ed25519 (`verify_strict`) + streaming SHA-256 verification against release `SHA256SUMS.txt.sig` with per-hop HTTPS redirect host pinning, live progress/speed/ETA bar, `[CANCEL]` / `[RETRY]`, TOCTOU re-hash before apply, lock-safe relaunch after `_instance_lock` drop (Inno Setup silent relaunch & cross-filesystem-safe atomic AppImage swap with rollback), and zero new external crates.
- **WinGet & SignPath readiness:** Pure-stdlib WinGet manifest generator (dual `user` / `machine` Inno scopes), secret-gated `winget-releaser` CI job, and `CODE_SIGNING_POLICY.md` / `PRIVACY.md` documentation.

### Fixed
- **CI & toolchain compatibility:** Fixed `rustc 1.101.0` Clippy `unnecessary_lazy_evaluations` lints in `ratrix-rtc` and `updater.rs`.

## [0.4.6] - 2026-12-21

- **Special Thanks:** Huge thanks to **Don** ([@STX05](https://github.com/STX05)) for helping implement and test the `v0.4.6` Windows, screenshare, audio, and NVENC/NVDEC fixes.

Real WebRTC AEC3 + HPF echo cancellation on Linux PipeWire and `cpal` ALSA/WASAPI, echo-safe capture DSP reordering with a mixed playback and soundboard reverse reference, `Balanced` (`Speakers & Everyday Calls`) default with one-time migration, simplified monochrome `Voice Mode` UI, tightened remote stream teardown, and `v0.4.6-rc` perf / GPU retention verification.

### Added
- **Real WebRTC AEC3 + HPF (`livekit::webrtc::native::apm::AudioProcessingModule`):** Wired WebRTC APM (`AEC3` + `HPF` ON, `AGC2` OFF, WebRTC `NS` OFF so `nnnoiseless` remains the sole NS stage) identically across Linux native PipeWire and `cpal` ALSA/WASAPI with zero new crates and zero `vendor/webrtc-sys/` edits. Guarded with `#[cfg(feature = "livekit-transport")]` so `--no-default-features` and `--no-default-features --features audio-io` keep compiling cleanly.
- **Mixed playback & soundboard reverse reference:** Added a bounded `250 ms` mono-folded `rtrb` reverse reference combining post-gain/post-deafen `Voice` + `ScreenShareAudio` and a wait-free recycling-ring `SoundboardReverseTap`, with stall-only draining (`> 4` frames → `<= 2`), `60 ms` seed delay (`DEFAULT_AEC_STREAM_DELAY_MS`), and full `Test Mic` / `Hear Yourself` bypass and reset.

### Changed
- **Echo-safe capture DSP order:** Reordered capture DSP to `raw mic (48 kHz, 10 ms) → APM (HPF + AEC3) → apply_soft_limited_gain → nnnoiseless RNNoise → MicSafetyLimiter → VoiceGate → Opus` so mid-call gain changes and soft-limiting do not distort echo cancellation (`50.78 dB` synthetic ERLE across `1.0x`, `0.75x → 4.0x`, and `4.0x`, `0.00 dB` delta).
- **Default `Balanced` (`Speakers & Everyday Calls`) with one-time migration:** Flipped `VoiceProfile` and `UiVoiceProfile` defaults to `Balanced` (AEC3 ON) so fresh installs are echo-cancelled out of the box, and added `voice_profile_balanced_default_migrated` in `prefs.rs` to migrate pre-`v0.4.6` configs once while permanently preserving any subsequent manual switch back to `StudioPure`.
- **Cleaner `Voice Mode` UI (`Settings -> Audio`):** Stripped multi-line descriptions and renamed options to plain single-line monochrome rows with right-aligned tags: `Headphones & Studio Mic` (`[96K · RAW]`), `Speakers & Everyday Calls` (`[48K · AEC3]`), and `Background Noise Filter` (`[RNNOISE]` `[ON]` / `[OFF]`). Kept the conditional `easyeffects_source` double-NS warning row intact.

### Fixed
- **Tightened remote stream teardown (`livekit_transport.rs`):** Updated `abort_remote_stream_task` / `abort_participant_remote_streams` with `250 ms` bounded `abort_and_await_*` helpers at async unsubscribe, unpublish, and disconnect sites (keeping `Drop` and the synchronous fallback non-blocking).
- **Screenshare rate adaptation & NVENC/NVDEC stability (`vendor/webrtc-sys`):** Tightened NVENC CBR VBV (`5 → 2` frames), enabled `zeroReorderDelay`, `enableAQ`, `requested_resolution_alignment = 2`, and `ScalingSettings(24, 37)`, and initialized `nv_profile_guid_` deterministically. Fixed NVDEC spin-loop, uncaught `NVDECException` aborts, missing-PLI stalls (`rust-sdks#1428`), startup PLI storm (`nFrameReturned == 0`), and dynamic resolution upscale (`720p → 1080p`) host-buffer reallocation.
- **Reconnect E2EE, Windows WGC/WASAPI & screenshare races:** Handled `RoomEvent::LocalTrackRepublished` to refresh stored track SIDs and re-sync sender E2EE keys after full reconnect; fixed Windows WGC `on_closed` teardown and Win10/23H2 FPS gating; fixed Windows WASAPI device refresh and 5 s loopback start timeout; fixed rapid `Stop → Watch` blanking, pop-out `DeferPoppedOut` re-attach, pop-out `[DOCK BACK]` / `[STOP WATCHING]` deferred-close handling, manual-viewer mid-share audio, `ScreenShareAudio` error signaling, `adaptive_stream = false`, and added 5 s structured screenshare telemetry.
- **AEC3 & PipeWire hardening:** Drained stale reverse-ring audio on bypass/init, fed zero frames on underflow, raised stall threshold to 80 ms with gradual catch-up, preserved `SoundboardReverseTap` on fallback, disabled libwebrtc mic double-DSP, switched remote Voice decode to mono (`1` ch), and reset PipeWire reconnect budgets + mic AEC on internal reconnect.

### Verified (`v0.4.6-rc` / `v0.4.6-rc2` Perf & GPU Retention)
- Live AEC3 added `+1.26 pp` avg CPU (`2.07% → 3.33%`) in `voice_call_encrypted` vs `v0.4.5-rc2` (`private_dirty -0.75 MB`, `pss_mb -10.02 MB`, `-4` threads / `-4` FDs, `app_shutdown 151.2 ms`).
- Prior `v0.4.5-rc3` Phase 8/9 NVDEC retention did not reproduce (standalone viewer `57 → 36` NV FDs / `186 → 57 MiB`; `v0.4.6-rc` `60 → 57` NV FDs / `308 → 240 MB` VRAM / `51 → 48` threads).
- Confirmed `post_full_disconnect` `anon_mb = 37.33 MB` reflects glibc `M_ARENA_MAX=2` + THP hysteresis after peak 1080p60 load (`post_voice_call` returned cleanly to `anon=20.95 MB` / `private_dirty=57.92 MB`).
- **`v0.4.6-rc2` update:** `822` passing tests; remote 1080p60 `-68 MB` VRAM / `-3.73 pp` CPU vs `v0.4.6-rc`; `post_full_disconnect` dropped to `290.5 MB` RSS / `61.1 MB` PrivateDirty / `20.9 MB` anon (`app_shutdown 191.8 ms`).

## [0.4.5] - 2026-12-21

Native Linux PipeWire voice/playback routing and smart audio device management, per-app screenshare audio voice-duplication fix, fullscreen auto-hide chrome, full `Stop Watching` / `auto_watch_screenshares` selective subscriptions, standalone pop-out screenshare window with cross-OS `Keep Always on Top`, and dual-client/auto-detecting QA perf tooling.

### Added
- **Native PipeWire voice/playback & smart audio device routing:**
  - Added safe native PipeWire backend on Linux (`ratrix-voice-mic`, `ratrix-voice-out`, `ratrix-soundboard-out`; `cpal` ALSA fallback only when the daemon is unavailable) following live `default.audio.source` / `default.audio.sink` (verified routing straight to `easyeffects_source` via `pw-link -l`) with `MEDIA_ROLE = Communication` / `Notification`, strict `target.object` pinning (`node.dont-fallback` / `node.dont-reconnect`), and `14.75s` bounded restart recovery. Reduced voice/screenshare thread and FD counts vs. `cpal` ALSA (`-5` threads, `-4` to `-8` FDs in `v0.4.5-rc3`).
  - Resolved real `is_default`, `node_name`, and `is_virtual` PipeWire metadata (keeping `Suspended` nodes selectable), filtered `.monitor` / `auto_null` / `Dummy Output`, and added Windows WASAPI `eCommunications` role tracking with `eConsole` fallback.
- **Smart audio UX & resilience:** Added resolved `System Default (<device>)` labels, crisp monochrome `[VIRTUAL]` / `[HARDWARE]` badges, dummy-output warning, non-destructive double-NS hint with `[TURN OFF]`, listen-only call join (`[NO MIC]`) on mic capture failure, and `classify_audio_device_error`.
- **Fullscreen auto-hide chrome:** Full-bleed canvas with floating top header, multi-stream strip, bottom control bar, and `STREAM` overlay auto-hiding after `2.75s` of mouse idle (hover, modal, popover, context menu, HUD, and no-video pin rules; error/warning banners and connection-health pill remain visible; fullscreen mouse-cursor auto-hide deferred because `gpui-0.3.0` keeps cursor hiding private).
- **Full `Stop Watching` / `Watch Stream` & `auto_watch_screenshares`:**
  - Unsubscribes both `Screenshare` video and `ScreenshareAudio` per `(participant_id, track_sid)` while keeping voice microphone untouched (`v0.4.5-rc2` Phase 8 while sharer remained active: `-68.31 MB` avg RSS, `-43.08 MB` `Private_Dirty`, `-68 MB` peak VRAM, `-3` NV FDs, `27.53% -> 3.40%` avg CPU).
  - Added persisted `auto_watch_screenshares` preference (default `true`) switching LiveKit to selective subscription (`auto_subscribe = false`) so low-end PCs skip initial screenshare decryption/decoding until clicking `[WATCH STREAM]`.
- **Pop-out screenshare window, context menus & `Keep Always on Top`:** Standalone `WindowKind::Normal` pop-out (`app_id: dev.ratrix.Ratrix.Popout`) with single-owner `VideoViewport` handoff, docked main-stage placeholder, matching main-stage and pop-out right-click menus (`ScreenshareAudio` controls, `Pop Out` / `Dock Back`, fullscreen toggle, `Keep Always on Top` OFF by default, `Stop Watching`), live topmost via Win32 `SetWindowPos` and X11 EWMH `_NET_WM_STATE_ABOVE` (reusing locked `x11rb = "=0.13.2"`), Wayland compositor-rule hint, and full teardown across close/disconnect/quit paths.
- **QA & perf tooling:** Added `scripts/local_test_stack.py --dual-client` (`--clients 2`, `--peer-binary`, isolated XDG stores, `SIGINT -> SIGTERM -> SIGKILL` teardown, `@bob` log preservation) and `scripts/perf_baseline.py` 11-phase auto-detection via opt-in `RATRIX_PERF_STATE_FILE` JSONL sink, terminal-width-clamped status lines, `remote_share_stopped_watching` phase, and backward-compatible `WARN (file-cache-only)` `--compare` logic.

### Changed
- **Honest `Balanced Call` profile copy:** Updated the `Balanced` voice-profile description to accurately reflect what runs today (`48 kHz Opus (48 kbps) with DTX/RED`, pairing with the RNNoise toggle); live WebRTC AEC3 is queued for `v0.4.6`.

### Fixed
- **Per-app screenshare audio voice-duplication fix (Linux):** Added `node.dont-fallback = "true"`, `node.dont-reconnect = "true"`, Ratrix own-node exclusions (`ratrix-voice-*`, `ratrix-soundboard-out`, `ratrix-voice-note-mic`, etc., without dropping unrelated apps' `WEBRTC VoiceEngine`), and bounded `AppAudioIdentity` re-acquisition on recreated app streams so paused/restarted apps stop falling back to the default mic/sink. Clarified the Windows `< 10 build 20348` `SystemLoopback` fallback warning.
- **Smart audio state & UI fixes:** Fixed temporary unplug fallback (Case 3) overwriting saved `rtc_prefs.json` device pins; suppressed spurious startup microphone-change notifications; fixed `[RESET AUDIO DEFAULTS]` button clipping in `Settings -> Audio`.
- **UI & attach fixes:** Fixed duplicate `vp.attach_stream` race and stale `active_video_stream` focus gap; removed duplicate legacy right-click listener on `stage-video-canvas`; added one-shot `auto_watch_screenshares` and video attach/detach diagnostic logs.

### Known Issues (Queued for `v0.4.6`)
- Real WebRTC AEC3 (`libwebrtc::native::apm::AudioProcessingModule` with mixed `Voice` / `ScreenShareAudio` / soundboard reverse reference and `Balanced` default) to eliminate acoustic speaker and 3.5 mm crosstalk echo.
- Investigate rare `v0.4.5-rc3` in-call NVDEC VRAM/NV FD retention (`349 MB` / `60` NV FDs in Phases 8–9, released cleanly to `63 MB` / `36` NV FDs on disconnect).
- Fullscreen mouse-cursor auto-hide (pending public cursor-hiding API in GPUI).

## [0.4.4] - 2026-12-21

Windows 10 WGC screenshare capability guards, call-stage UI clipping and header deduplication fixes, size-tuned release profile with hot-crate `opt-level = 3` overrides, and expanded `/proc/<pid>/smaps_rollup` perf telemetry.

### Changed
- **Release size & file-backed memory optimization:** Enabled `[profile.release]` `opt-level = "s"` with `opt-level = 3` overrides on hot media/crypto/RTC/UI crates (`nnnoiseless`, `yuv`, `pbkdf2`, `sha2`, `hmac`, `chacha20poly1305`, `ratrix-media`, `ratrix-rtc`, `ratrix-ui`), shrinking the Linux release binary from `122M` to `89M` (~27%) and reducing `pss_file_mb` by ~`16–30 MB` across active/idle/post-disconnect phases compared to `opt-level = 3` (inherited automatically by GitHub Actions release builds).
- **Perf telemetry (`scripts/perf_baseline.py`):** Added backward-compatible `/proc/<pid>/smaps_rollup` metrics (`private_clean_mb`, `shared_clean_mb`, `pss_mb`, `pss_file_mb`, `file_pmd_mapped_mb`, `anon_huge_pages_mb`) and informational `heap_plus_anon_mb` rows.

### Fixed
- **Windows 10 WGC screenshare crash fix:** Added safe `GraphicsCaptureApi::is_*_supported()` capability guards in `crates/ratrix-media/src/windows/wgc.rs` for `DrawBorderSettings`, `CursorCaptureSettings`, and `MinimumUpdateIntervalSettings` (fixing `BorderConfigUnsupported` on Windows 10 22H2 / build `19045` and preventing secondary `MinimumUpdateIntervalUnsupported` failures), falling back cleanly to `::Default` with a single startup warning log across `WindowId`, `MonitorId`, and `PortalPicker`.
- **Call-stage UI clipping & header dedup:** Deduplicated `STREAM · @user [AUDIO] [VOL]` between the Call Stage header and video canvas overlay when the overlay is visible (with safe fallback when `focused_remote_participant` is `None` and narrow-width canvas truncation); fixed right-edge clipping of `Collapse` and `Dismiss`; added wrapping to `[RTC ERROR]` / `[AUDIO CAPTURE UNAVAILABLE]` banners; added `.min_w_0()` across Layout A/B/C and fullscreen theater containers and `.whitespace_nowrap()` on `mono_call_e2ee_badge`.

## [0.4.3] - 2026-12-20

Duplicate DM prevention and invite gating, sender-side anti-ear-rape microphone limiting, local mic-test loopback with peer-visible `TESTING MIC` badge, Windows screenshare mouse-lag mitigation, smooth-FPS adaptive screenshare, compact bad-connection health pill, and E2EE reconnect/diagnostic hardening.

### Added
- **Settings -> Audio Mic-Test Playback (`Hear Yourself`) & Peer `TESTING MIC` Badge:**
  - Added an opt-in local microphone loopback toggle (`Hear Yourself`, default `OFF`) available both idle and in-call, routed through `MicDspProcessor` (`mic_input_gain`, RNNoise, and `-1.5 dBFS` `MicSafetyLimiter`) under Ratrix's own playback process/node so Linux PipeWire and Windows WASAPI screenshare echo exclusion stay intact.
  - Published ephemeral in-call `testing_mic` state over the `m.ratrix.mic_test` LiveKit data topic (rejecting unencrypted packets in encrypted calls), silencing outbound call audio while testing, suppressing the speaking ring, displaying a compact monochrome `TESTING MIC` badge locally and for peers, and cleaning up automatically on stop, tab switch, modal close, call leave, or disconnect.
- **Sender-Side Anti-Ear-Rape `MicSafetyLimiter`:**
  - Added a zero-alloc safety peak limiter (`-1.5 dBFS` / `0.8414` linear hard ceiling, `0.5 ms` attack with instant sample-1 clamp, smooth `f64`-envelope `~100 ms` release, NaN/Inf sanitization, unity gain for normal speech) applied strictly at the end of `MicDspProcessor::process_chunk_in_place` so sudden yells, bumps, or `4.0×` input gain cannot hurt listeners' ears while leaving listener-side per-participant volume boosts above `100%` untouched.
- **Compact Bad-Connection Status Pill:**
  - Extracted inbound video `freeze_count_delta` / `total_freeze_duration_ms_delta` and outbound `QualityLimitationReason::Bandwidth` (`bandwidth_limited`), driving a pure hysteresis state machine (`POOR CONNECTION` / `LOW BANDWIDTH`, 2-tick enter / 4-tick exit) rendered left of `[E2EE]` in the shared top bar across Layouts A/B/C and as a non-interactive top-right overlay in fullscreen stage mode.
- **Live Two-Peer E2EE Repro Test:**
  - Added an `#[ignore]` live SFU test (`live_e2ee_two_peer_rejoin_and_mismatched_key_index_repro`) verifying mismatched key indices (`0` vs `3`) and disconnect/rejoin with fresh `key_index=0` bytes against a real LiveKit SFU.

### Changed
- **Smooth-FPS Adaptive Screenshare:** Switched `build_screenshare_video_publish_options` from `DegradationPreference::MaintainResolution` to `DegradationPreference::MaintainFramerate` and enabled `FecProtection::adaptive()` across all codecs and hardware/software backends while keeping `simulcast: false`, `dynacast: true`, and `adaptive_stream: true` so framerate stays smooth instead of dropping toward slideshow fps under congestion.

### Fixed
- **Duplicate DMs & Pending DM Invitation Gate:**
  - Reused existing joined or invited 2-member DM rooms in `start_direct_message` instead of creating duplicates, and repaired missing `m.direct` account-data entries on `accept_invite`.
  - Added `dedupe_dm_rooms_by_peer` across Layouts A/B so each peer MXID renders at most once (preferring joined > invited > peer-joined > peer-invited/left > higher unread count > deterministic tie-break), added a DM-invite count badge on the DM space rail icon, switched the invited-room composer bar to `AcceptInvite` / `DeclineInvite`, and blocked `CoreCommand::SendMessage` (with a waiting status hint in the composer) for both incoming `is_invited` and outgoing `DmPeerStatus::Invited` DM rooms.
- **Windows Screenshare Mouse-Lag Mitigation:**
  - Added `WgcBufferPool` recycled BGRA buffers in `crates/ratrix-media/src/windows/wgc.rs` to eliminate per-frame full-BGRA heap churn, switched the preview tee to zero-clone `Arc<RawVideoFrame>` sharing, and downscaled oversized BGRA frames into a reused scratch buffer before `argb_to_i420`.
- **E2EE Reconnect & Diagnostic Hardening:**
  - Added `ParticipantKeyRing::reset_remote_keys_applied` on `TransportEvent::ParticipantDisconnected` so reconnects cleanly reinstall remote keys even without a `MembersSnapshot` removal.
  - Stopped the redundant 1-hop `key_indices=[0]` resend when a fresh `ParticipantKeyRing` records a peer's first-ever key right after sending ours (preserving crash-rejoin invalidation when an existing peer's bytes change).
  - Added `warn!` logging on JWT `actual_identity != req_local_identity` mismatches and included `latest_key_index` across room connect, publish reassert, and remote-key restore logs.

## [0.4.2] - 2026-12-20

Major audio, screenshare echo-exclusion, noise-suppression, device-hotplug, E2EE stability, and memory-retention release.

### Added
- **Screenshare Audio Self-Echo Exclusion (Linux + Windows):**
  - Replaced blind `STREAM_CAPTURE_SINK = "true"` on Linux with per-app PipeWire `Stream/Output/Audio` capture via registry `global`/`global_remove`, excluding Ratrix's own playback (`self_pid`, `ratrix`, `alsa_playback.ratrix`, `PipeWire ALSA [ratrix]`) and EasyEffects internal filter/loop nodes (`ee_soe_*`, `ee_sie_*`, `easyeffects_sink`/`source`) regardless of sink routing, mixed every 10 ms with bounded queues and soft limiting (`pipewire v0_3_44` / stock `0.3.48` compatible).
  - Switched Windows `SystemLoopback` to `PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` via `AudioClient::new_application_loopback_client(self_pid, false)` (skipping `get_mixformat()`/`is_format_supported()`), with graceful default-render fallback and a warning on builds `< 20348`.
- **Automatic Audio Device / Default / Driver Change Detection & Toast:**
  - Added cross-platform 400 ms debounced watchers (`ratrix-pw-devwatch` via PipeWire `default` metadata + registry with reconnect backoff on Linux; `ratrix-wasapi-devwatch` via `IMMNotificationClient` + `IAudioSessionEvents::OnSessionDisconnected` on Windows).
  - Added interactive bottom-right `#audio-device-toast` inside `#floating-toast-stack` (12 s generation-guarded auto-dismiss): auto-switch `[Keep]`/`[Revert]` when following `System Default`, prompt `[Switch]`/`[Keep]` when a healthy pinned device's OS default changes, auto-fallback `[OK]`/`[Audio Settings]` when a pinned device disappears, and `[Switch back]`/`[Keep]` when it returns.
- **Built-In Pure-Rust RNNoise (`nnnoiseless = "0.5.2"`, `default-features = false`):**
  - Pre-allocated `Box<DenoiseState<'static>>` and boxed 480-sample scratch buffers outside the mic capture loop (zero per-frame heap allocation, NaN-safe soft clamping).
  - Enabled by default with one-time `noise_suppression_default_on_migrated` migration in `rtc_prefs.json` (preserving explicit opt-outs afterwards) and a live monochrome toggle in `Settings -> Audio`.
- **Smart Single-Sided Stereo Mic Fold & Input Gain:**
  - Added `SmartStereoToMonoFolder` (EMA + hysteresis) to prevent `-6 dB` attenuation on L-only or R-only stereo USB mics without boosting balanced stereo.
  - Added persisted `mic_input_gain` (`0.5..=4.0`, default `1.0`) with soft-limited gain pre-VAD and a monochrome stepped slider in `Settings -> Audio`.

### Changed
- **Linux Allocator Retention (`M_ARENA_MAX = 2`):** Capped glibc dynamic malloc arenas to `2` at startup via `ratrix_media::configure_glibc_arena_limit()` (invoked single-threaded before threads spawn; respects explicit `MALLOC_ARENA_MAX` overrides), benefiting direct binary launches, `.deb`/`.rpm`, and AppImage alike.
- **Deafen Preserves Screenshare Audio:** Deafen now silences microphone/PTT, remote `AudioTrackRole::Voice`, and soundboard SFX while keeping incoming `ScreenShareAudio` audible (`pb.set_output_muted(true)` is no longer set on deafen) and keeping screenshare audio sliders enabled.
- **Audio Diagnostics & Log Hygiene:** Added one-shot `INFO` logs for audio open/fallback (rate, channels, sample format), first outbound/inbound audio frames, and E2EE key-sync transitions; downgraded steady-state 5 s stage telemetry to `DEBUG`; split mixer telemetry into `participants`, `voice_tracks`, and `screenshare_tracks`.
- **Release Workflow Hygiene (`.github/workflows/release.yml`):** Added `concurrency:` (`${{ github.workflow }}-${{ github.ref }}`, `cancel-in-progress: false`) and bumped `actions/checkout` (`v4 -> v5`), `actions/upload-artifact` (`v4 -> v6`), and `actions/download-artifact` (`v4 -> v7`) for Node.js 24 support.

### Fixed
- **Screenshare Audio Default ON & Failure Propagation:** Fixed `EncoderRackFormState::new` defaulting `include_system_audio` to `false` instead of `true`; set `application.name = "Ratrix"` and explicit `FL`/`FR` channel positions on PipeWire audio streams; added prompt startup error reporting and late-disconnect/error propagation (`ended_rx`) across PipeWire and WASAPI so `[AUDIO]` never stays falsely ON.
- **E2EE Key-Index Reassert & Ping-Pong Storm:** Reasserted local key index before syncing `FrameCryptor` on both `publish_microphone` and `publish_screenshare_audio`; fixed the ~2×/sec `key_index=0` ping-pong storm by treating announcements as fresh only when key bytes actually change (preserving crash-rejoin refresh) and deduplicating `set_participant_key` calls via `remote_keys_applied` and unique target identities.
- **Audio I/O Recovery & Re-Priming Safety:** Mic/playback threads now read live `AudioDeviceSelection` on reopen, escalate sustained xruns (12 in 3 s) or 1500 ms callback stalls to stream recovery, and guard `PlaybackRingReader::fill_output` against silent re-priming loops on large hardware periods (`>= 30 ms`).
- **Soundboard Resume Drop & Error Visibility:** Deferred and replayed pending soundboard clip trigger commands when `s.play()` resume fails (with stream recovery and `warn!` logging), and surfaced fetch/decode failures via UI error toasts.
- **Duplicate `screenshare_audio_stopped` Event:** Fixed short-circuit `||` leaving `local_screenshare_audio_published = true` during `stop_screenshare`, preventing a duplicate stop log on `leave_call`.
- **Mic Gate Telemetry Alignment:** Fixed `spawn_mic_gate_pump` pairing instantaneous closed-gate `raw` silence with stale open-gate `post_gate` peaks by tracking aligned per-frame and per-window levels.

## [0.4.1] - 2026-12-20

Screenshare and video performance, MatrixRTC E2EE crash-rejoin stability, bounded shutdown and exit-crash fixes, telemetry/test reliability improvements, and the verified `v0.4.1` performance baseline.

### Performance
- **Screenshare & Video:** Re-enabled `yuv` AVX2/SSE4.1 SIMD color conversion, moved `CudaContext` ownership to per-encoder/decoder instances, switched `NvDecoder` from hardcoded 4K surface pools to dynamic stream-sized pools with mid-stream upscale support, fixed the `NvDecoder` CUDA stream leak and `Release()` teardown, added OS heap reclaim on video stream detach, and added inbound remote video `decoder_implementation` logging across single-PC and dual-PC stats.
- **Verified `v0.4.1` baseline (`docs/perf/baselines/v0.4.1.{json,md}`, `docs/perf/HISTORY.md`, compared to `v0.4.0`):**
  - Logged-out idle: `196.1 MB` RSS avg (`-0.4 MB`), `48.3 MB` `Private_Dirty`, `0.00%` CPU avg, `35 MB` VRAM, `23` threads.
  - Logged-in idle: `227.8 MB` RSS avg (`+0.2 MB`), `52.7 MB` `Private_Dirty` (`-1.0 MB`), `0.00%` CPU avg (`-0.13%`), `51 MB` VRAM, `22` threads (`-2`).
  - Voice-only encrypted call: `304.3 MB` RSS avg (`-15.1 MB` / `-4.7%`), `77.0 MB` `Private_Dirty` (`-1.5 MB`), `51 MB` VRAM, `39` threads.
  - Remote 1080p60 screenshare: `606.5 MB` peak RSS (`-246.5 MB` / `-28.9%` vs `853.0 MB`), `595.9 MB` avg RSS (`-253.8 MB` / `-29.9%`), `308 MB` peak VRAM (`-92.0 MB` / `-23.0%`).
  - Post-full-disconnect recovery vs idle: `+95.4 MB` RSS (`-17.9 MB` vs `+113.3 MB`), `+12.0 MB` VRAM (`-32.0 MB` vs `+44.0 MB`), `0` PipeWire `memfd` delta.
  - Shutdown: `40.5 ms` (`-30.1 ms` / `-42.6%` vs `70.6 ms`, budget `5000 ms`, `PASS`; measured via `trigger=sigterm`).
  - **Caveat on workload-driven deltas:** The automated comparator flags `10` regressions and `4` warnings — notably higher active CPU during local (`15.47%` vs `3.07%`) and remote (`73.94%` vs `24.60%`) 1080p60 screenshare, higher `Private_Dirty`/`anon` in `local_share_1080p60` (`+19.1 MB`/`+18.4 MB`) and `post_full_disconnect` (`+20.9 MB`/`+20.9 MB`), higher `remote_share_1080p60` heap (`33.0 MB` vs `19.2 MB`, `WARN`), and `+4` threads during remote share (`55` vs `51`; `+3` vs idle after disconnect).

### Changed
- **UI & Release Hygiene:** Switched sidebar voice participant rows with active badges to a clean two-line layout so usernames stay readable, renamed the call stage `"Encoder"` button to `"Screenshare"`, enabled Linux VA-API in CI/release builds with post-build NVENC/VA-API symbol verification, and added the 10-phase local-stack performance baseline harness (`scripts/perf_baseline.py`).
- **Minimize to Tray Default:** Enabled **Minimize to System Tray on Close** by default with a one-time upgrade migration (`minimize_to_tray_default_on_migrated`) and `rtc_prefs.json` persistence so existing installs default to tray-on-close while preserving any later manual opt-out in Settings.
- **Updater Terminal Layout:** Reorganized the Linux and Windows interactive update terminals with a clean monochrome header (`RATRIX UPDATER`, version transition, package format), numbered step stages, `NO_COLOR`/ASCII-safe output, and clear exit-status footers while keeping all command, confirmation, and checksum safety behavior identical.

### Fixed
- **MatrixRTC E2EE Stability:** Fixed crash-rejoin ghost memberships by cancelling stale MSC4140 delayed leaves and moving heartbeat startup after membership publish; fixed stuck `[E2EE: SYNCING]` after crash-rejoin via fresh-key delivery invalidation, bounded periodic local-key retries, disconnect E2EE status refresh, and scoping expected peer counts to live SFU participants.
- **Shutdown Reliability:** Replaced lossy `try_send` shutdown with a non-dropping watch/bounded-send exit path under a shared 4s overall deadline and bounded runtime teardown; added explicit timeouts to Linux `ksni` tray updates/shutdown, `CoreActor` effect drain and private RAM wipe, and audio/soundboard/PTT stoppers on Linux and Windows; parallelized `LiveKitSession::disconnect` and `DesktopMediaHost` voice-note drain; and flushed pending room drafts on tray quit.
- **Exit Segfault (`vendor/gpui_renderer_wgpu`):** Added `ReclaimController` using `Condvar` + deterministic `JoinHandle::join()` for `wgpu-atlas-reclaim` and `wgpu-atlas-recycle-sweep` on `WgpuAtlas::drop` and `handle_device_lost`, preventing a `SIGSEGV` in `libnvidia-glcore.so` during exit-time library teardown (with unit tests in `tests/gpui_vendor_patches.rs` and documentation in `vendor/gpui_renderer_wgpu/RATRIX_PATCH.md`).
- **Shutdown Panic (`crates/ratrix/src/main.rs`):** Switched shutdown deadlines from `tokio::time::Instant` to `std::time::Instant` and wrapped timeouts inside `bg_runtime.block_on(...)` to fix a panic-on-exit (`there is no reactor running`); downgraded expected `Disconnected` shutdown-channel logs to `debug!`.
- **Telemetry Accuracy (`crates/ratrix-rtc/src/livekit_transport.rs`):** Fixed single-PC packet-loss counter blending in `apply_inbound_rtp` by tracking `has_outbound_packets` across outbound and remote-inbound RTP stats before adding inbound counters.
- **Test Reliability (`crates/ratrix-core/src/actor.rs`):** Deflaked `actor_drives_mock_backend_over_bounded_flume_channels` by skipping trailing `CoreEvent::StateChanged` snapshots inside a bounded timeout loop.

## [0.4.0] - 2026-12-19

Native Windows support, a 12-piece memory and performance teardown across idle, voice, and screenshare paths, and profiling/audit budget gates for verified resource targets.

### Added
- **Native Windows support (`x86_64-pc-windows-msvc`):**
  - MSVC build with bundled SQLite and a static (`/MT`) CRT aligned with LiveKit's `webrtc.lib`, configured in `.cargo/config.toml`.
  - Runtime support with COM-isolated hardware probing on a dedicated thread, resilient handling of transient `cpal` `Xrun` audio errors, and main-thread system tray updates.
  - GUI-subsystem release `ratrix.exe` (no console window) with an embedded application icon and `VERSIONINFO`.
- **Dual-OS CI and release workflows:** CI builds and tests on Linux and Windows. Tagged releases add `ratrix-<tag>-x86_64-pc-windows-msvc.zip` next to the Linux `.AppImage`, `.tar.gz`, `.deb`, and `.rpm`, covered by a single `SHA256SUMS.txt`. The release workflow can be dry-run via `workflow_dispatch` without publishing.
- **Memory, VRAM & thread profiling and live audit gates:** added a Linux memory/VRAM/thread profiler (Pass 0) and expanded `scripts/ratrix_live_audit.py` with `/proc/<pid>/smaps` and VRAM telemetry, deduplicated checks, and calibrated `v0.4.0` budget gates.

### Changed
- **Vendored Linux renderer and codec patches:** vendored minimal Linux GPUI patches (`gpui_renderer_wgpu` Vulkan-first backend selection with the upstream Vulkan+GL fallback; `gpui_platform_linux` 4-worker pool cap) and `webrtc-sys` lazy CUDA/NVENC/NVDEC probing, with diffs documented in each crate's `RATRIX_PATCH.md`.
- **Matrix SDK, storage, and state lifecycle:** single-process SDK lock and per-store instance lock, event cache disabled, bounded SQLite caches/maps, trimmed Tokio worker pool, `Arc` copy-on-write `AppState`, `CoreActor` burst coalescing, bounded room timelines, capped animations/failures, off-room preview eviction, tighter `RenderImage` and private RAM budgets, deferred updater, and capped session logs.
- **Audio and video pipelines:** event-driven audio I/O wakeups with a zero-allocation hot path and soundboard idle pause; zero-copy YUV and pooled video buffers with paint-gated decode and `WgpuAtlas` video texture pooling; bounded PipeWire capture buffers with pooled capture/preview frames and post-share heap trimming.

### Performance
- **Verified `v0.4.0` resource highlights:**
  - Idle: `199.6 MB` RSS, `48.8 MB` `Private_Dirty`, `23` threads, `0.17%` steady CPU, `35 MB` VRAM.
  - Voice-only call: `313.3 MB` RSS, `52.7 MB` VRAM with lazy CUDA and zero `cuda-EvtHandlr` wakeups.
  - 1080p remote screenshare: `428.4 MiB` RSS with paint-gated hidden decode (`0.00/s`) and `WgpuAtlas` video texture pooling.
  - 1080p60 NVENC send: bounded PipeWire buffers, pooled capture/preview frames, `+0.035 MB` `[heap]` and `0.0 MB` PipeWire `memfd` delta across cycles.

### Fixed
- **Windows updater:** Standalone installs open the latest GitHub Release page instead of passing the Linux `install.sh | bash` command to `cmd.exe`, and background update helpers no longer flash a console window.
- **Linux remote install:** `assets/linux/install.sh` supports remote `curl | bash` mode for standalone updater flows.

## [0.3.3] - 2026-12-16

Stabilization release resolving MatrixRTC encrypted/unencrypted voice interop, multi-client call takeover, Wayland/PipeWire & NVENC screenshare reliability, 4S recovery & SAS verification UX, UI declutter with restrained semantic accents, CLI/updater fixes, and structured session diagnostics.

### Fixed
- **MatrixRTC Voice & Call Interop (`BUG-001`, `BUG-004`):**
  - Fixed two-way encrypted and unencrypted call interop with Element Web, Element Call, and Zam: added single-object and array `io.element.call.encryption_keys` wire parity (`WireMediaKeysField` + `to_element_call_wire_json`), `KeyDerivationAlgorithm::HKDF` key derivation, MSC4143 `m.call.member` parsing, fail-closed room-encryption E2EE gating, bounded early-key buffering, and remote audio frame resampling.
  - Added multi-client same-account call auto-yield (`"Call moved to another device"`), join-time other-device takeover confirmation, and disabled/faded `Join Call` buttons while already in a call.
- **Screenshare Reliability (`BUG-002`):**
  - Added ~1 Hz PipeWire/Wayland idle keepalive and debounced late-joiner keyframe refresh, reconnecting same-device E2EE key redelivery, odd-dimension and padded-stride capture/decode safety, XDG portal `Session.Closed` handling, fresh-share `restore_token` reset, abrupt `ParticipantDisconnected` track cleanup, and automatic runtime fallback to `Software` on hardware publish failure.
- **4S Recovery & Verification UX (`BUG-003`):**
  - Translated `m.cross_signing.master` and secret-storage mismatch errors into plain English, added guided `"Verify with Another Device (Emoji)"` SAS fallback in `Settings -> Security`, eliminated duplicate floating `#error-status-toast` popups behind active modals, and deduplicated the E2EE verification state watcher.
- **UI Declutter, CLI & Diagnostics (`BUG-005`, `BUG-006`, `BUG-007`, `BUG-008`):**
  - Added `--version` / `-V` CLI flag (printing `ratrix <version>` and exiting `0` before GUI/runtime init) and guarded against stale `update_check.json` release URLs for same-or-older versions.
  - Formatted Matrix Room v12 `i64::MAX` (`UserPowerLevel::Infinite`) creators as `CREATOR` in the Members drawer and popover.
  - Collapsed stacked top banners into a single priority-ordered `32px` slot with a `+N` pending chip, softened secondary room-header controls, and added restrained green (`OK`), amber (`WARN`), and red (`DANGER`) semantic accent tokens on the dark monochrome base.
  - Added rotating session diagnostic logs (`$XDG_STATE_HOME/ratrix/logs/ratrix-session.log`) with `Settings -> General` export actions (`Open Logs Folder`, `Copy Log Path`), and upgraded `scripts/local_test_stack.py` with disposable local Element Web 2-client testing.

## [0.3.2] - 2026-12-14

Zero-touch multi-distro Linux packaging across NixOS, Debian/Ubuntu (`apt`), Fedora (`dnf`), Arch/CachyOS (AUR `ratrix-bin`), and Flatpak/Flathub.

### Added
- **NixOS / Nix Flake (`flake.nix`, `flake.lock`):**
  - Added reproducible `x86_64-linux` flake (`packages.default`, `packages.ratrix`, `apps.default`, `devShells.default`) using `rustPlatform.buildRustPackage`, `autoPatchelfHook`, and `wrapProgram` for `dlopen` Vulkan, PipeWire, Wayland, GLVND, `libxkbcommon`, and VA-API libraries.
- **Signed APT & DNF GitHub Pages Repository (`packaging/linux-repos/*`):**
  - Added `build_deb.sh` (`ratrix_<version>_amd64.deb`), `build_rpm.sh` (`ratrix-<version>-1.x86_64.rpm` via Fedora container/`rpmbuild`), and `publish_pages_repo.sh` (signed `apt/` + `dnf/` metadata and monochrome `index.html`).
  - Wired `.deb` and `.rpm` release asset uploads plus conditional GPG-signed `gh-pages` deployment into `.github/workflows/release.yml`.
- **Automated AUR `ratrix-bin` Publisher (`packaging/aur/*`):**
  - Added `PKGBUILD.template` and `update_aur.sh` to render `PKGBUILD` + `.SRCINFO` from release tag checksums, wired into `.github/workflows/release.yml` when `AUR_SSH_PRIVATE_KEY` is configured.
- **Flathub Manifest & AppStream Metainfo (`packaging/flatpak/*`):**
  - Added `dev.ratrix.Ratrix.yml` (with `x-checker-data` auto-update tracking), `dev.ratrix.Ratrix.metainfo.xml`, and `dev.ratrix.Ratrix.desktop`.
- **Packaging Validator (`scripts/validate_packaging.py`):**
  - Added deterministic `--self-test` and repo validation covering Nix flake structure, AUR rendering, Flatpak/AppStream schemas, APT/DNF scripts, and GitHub Actions workflows, integrated into `.github/workflows/ci.yml`.

### Changed
- **Documentation (`README.md`):** Added the multi-distro **Install on Linux** guide covering AUR, `apt`, `dnf`, Flatpak, NixOS `nix run`, and `.tar.gz` release archives.

## [0.3.1] - 2026-12-14

Adaptive release update notifications, first-time Matrix onboarding, NixOS runtime guidance, MSC4075 incoming/outgoing call ringing, Call Stage fullscreen/resize controls, and reliability fixes across auth, audio, and sync.

### Added
- **Adaptive Update Notifier (`ratrix`, `ratrix-ui`):**
  - Background GitHub Releases check (`ETag` + 24-hour cache in `$XDG_CACHE_HOME/ratrix/update_check.json`) with runtime install-source detection (`GitSource`, `Apt`, `Dnf`, `PacmanAur`, `Flatpak`, `Nix`, `StandaloneBinary`).
  - Compact monochrome `[UPDATE vX.Y.Z]` banner with `[UPDATE]`, `[RELEASE NOTES]`, and `[DISMISS]` actions, plus `Settings -> General` auto-check toggle and `[CHECK FOR UPDATES NOW]` control.
  - Clicking `[UPDATE]` copies the tailored update command to the clipboard and opens the user's terminal emulator with an interactive `[Enter]` confirmation prompt (never auto-executing privileged or build commands).
- **First-Time Matrix Setup Guide & NixOS Hint:**
  - Collapsible/dismissible monochrome **First-Time Matrix Setup Guide** card on the Login view covering account creation, local SQLite passphrase (when no OS keyring is running), and browser sign-in.
  - Added `/etc/NIXOS` detection and `steam-run-free` / `programs.nix-ld` runtime instructions to `assets/linux/install.sh` and `README.md`.
- **Call Stage Fullscreen, Resize & MSC4075 Calling:**
  - Interactive Call Stage fullscreen (`F11`) and drag-resize handles across Layouts A and B.
  - MSC4075 (`m.call.notify`) incoming call banners, outgoing ringback, and synthesized dual-tone ringtones.

### Changed
- **Release & Documentation Polish:** Placed prebuilt GitHub Releases tarball installation above source builds in `README.md` and added NixOS runtime guidance.

### Fixed
- **Authentication & Session Persistence:** Preserved OAuth/keyring sessions reliably across restarts and improved account-creation discovery on the login screen.
- **Audio & Voice Pipeline:** Prevented microphone dropouts when switching voice profiles, added `Reset Audio Defaults`, and enabled mid-call audio device rebinding.
- **Sync, Typing & Avatars:** Enforced a 30-second typing indicator TTL, fixed own-message unread counts, and resolved `mxc://` room/user avatar loading.

## [0.3.0] - 2026-12-13

Interactive E2EE verification and key recovery, Space management and MSC1772 channel ordering, screenshare system audio, per-stream participant volume mixing, composer drafts/attachments/voice notes, global `Ctrl+K` quick switcher, and core SDK/security modernization.

### Added
- **Interactive E2EE Verification & Key Recovery:**
  - Full interactive SAS emoji and decimal verification modal for cross-verifying own devices and other Matrix users.
  - Dedicated `Settings -> Security` panel with Secret Storage (4S) recovery-key backup, restore, and reset workflows plus explicit cross-signing and recovery status reporting.
- **Space Management & MSC1772 Channel Ordering:**
  - Dedicated Space Settings modal for editing Space profile/avatar, managing child rooms, and reordering Space channels via MSC1772 lexicographical order keys.
- **Screenshare System Audio:**
  - Captures system audio during screensharing (PipeWire sink-monitor on Linux; WASAPI loopback on Windows) onto a dedicated `48 kHz` stereo LiveKit screenshare-audio track with AEC, NS, and AGC bypassed.
  - Pre-share and live mid-share system-audio toggles alongside remote `[AUDIO]` indicators for streams publishing audio.
- **Per-User & Per-Stream Volume Mixer:**
  - Lock-free `0%–200%` saturating volume gain and independent local mute controls for each participant's `Voice` and `Screenshare Audio` streams via a participant mixer popover, persisted automatically across sessions.
- **Composer Power Features:**
  - Per-room persistent message drafts with sidebar `[DRAFT]` indicators.
  - `Ctrl+V` clipboard image paste and native file drag-and-drop into an attachment staging tray before sending.
  - `16 kHz` WAV voice-note recording with live recorder controls and MSC3245 waveform metadata.
- **Global Quick Switcher (`Ctrl+K`):**
  - Instant monochrome navigation palette across Spaces, rooms, DMs, and voice channels with `@` (DMs), `#` (rooms), `!` (Spaces), and `*` (unread) prefix filters, deterministic fuzzy ranking, recency history, and safe voice-channel activation.
- **Automated Integration & Local Live-Audit Stack:**
  - Added cross-crate `v0.3.0` end-to-end feature and regression test suite (`tests/v030_feature_matrix.rs`).
  - Added a disposable local Matrix (Continuwuity) + LiveKit SFU + MatrixRTC JWT test stack (`scripts/local_test_stack.py`) and upgraded `scripts/ratrix_live_audit.py` for encoder, screenshare-audio, voice-note, and PipeWire leak checks.

### Changed
- **Unified Space Channel Sidebar Ordering:** Space text and voice channels now render in deterministic MSC1772 order across the sidebar.
- **Strict Cross-Signing Status Reporting:** Own-device verification badges (`[E2EE: VERIFIED]` / `[E2EE: UNVERIFIED]`) now reflect truthful cross-signing verification state rather than assuming local trust.

### Fixed
- **Pinned Active Space on Channel Creation:** Creating a new text or voice channel inside a Space keeps that Space active instead of switching back to Direct Messages.
- **Deterministic PipeWire Audio Teardown:** Stopping screenshare audio or ending a screenshare cleanly tears down PipeWire sink-monitor nodes with zero leaked streams or lingering file descriptors.

### Security
- **Eliminated `grid` (`CVE-2026-42199`):** Upgraded `gpui` to `0.3.0` and `taffy` to `0.16.1`, removing the `grid` transitive dependency completely from `Cargo.lock`.
- **Updated SQLite Native Binding:** Upgrading to `matrix-sdk 0.20.0` updated transitive `libsqlite3-sys` to `0.39.1` (Linux builds continue linking dynamically against system `libsqlite3.so`).

### Dependencies
- Upgraded core dependencies to `livekit 0.13.0` (`libwebrtc 0.5.0`, `webrtc-sys 0.4.0`), `matrix-sdk 0.20.0`, `ruma 0.18.0`, `gpui 0.3.0`, and `taffy 0.16.1`.
- Removed the legacy `vendor/xattr-compat` compatibility crate from the workspace and dependency graph.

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

[Unreleased]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.5.2...HEAD
[0.5.2]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.16...v0.5.0
[0.4.16]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.15...v0.4.16
[0.4.15]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.14...v0.4.15
[0.4.14]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.13...v0.4.14
[0.4.13]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.12...v0.4.13
[0.4.12]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.11...v0.4.12
[0.4.11]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.10...v0.4.11
[0.4.10]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.9...v0.4.10
[0.4.9]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.8...v0.4.9
[0.4.8]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.7...v0.4.8
[0.4.7]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.6...v0.4.7
[0.4.6]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.5...v0.4.6
[0.4.5]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.4...v0.4.5
[0.4.4]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.3...v0.4.4
[0.4.3]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.2...v0.4.3
[0.4.2]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.1...v0.4.2
[0.4.1]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.4.0...v0.4.1
[0.4.0]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.3.3...v0.4.0
[0.3.3]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.2.1...v0.3.0
[0.2.1]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.1.1...v0.2.0
[0.1.1]: https://github.com/M-K-B-Solutions/Ratrix/compare/v0.1.0-beta...v0.1.1
[0.1.0-beta]: https://github.com/M-K-B-Solutions/Ratrix/releases/tag/v0.1.0-beta
