<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/github-banner.png">
    <source media="(prefers-color-scheme: light)" srcset="assets/github-banner-light.png">
    <img alt="Ratrix — Rust Matrix & MatrixRTC Desktop Client" src="assets/github-banner.png" width="100%">
  </picture>

  <br />
  <br />

  [![CI](https://img.shields.io/github/actions/workflow/status/M-K-B-Solutions/Ratrix/ci.yml?branch=main&style=flat-square&label=CI&color=0A0A0A&labelColor=141414)](https://github.com/M-K-B-Solutions/Ratrix/actions/workflows/ci.yml)
  [![Release](https://img.shields.io/github/v/release/M-K-B-Solutions/Ratrix?style=flat-square&label=release&color=0A0A0A&labelColor=141414)](https://github.com/M-K-B-Solutions/Ratrix/releases)
  [![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-0A0A0A?style=flat-square&labelColor=141414)](LICENSE-MIT)
  ![Linux x86_64](https://img.shields.io/badge/Linux-x86__64-0A0A0A?style=flat-square&labelColor=141414)
</div>

# Ratrix

**Ratrix** is an early-stage beta (`v0.5.x`) desktop client for Linux and Windows (`x86_64`) for **Matrix** and **MatrixRTC**, written in Rust on top of [GPUI](https://www.gpui.rs/), [`matrix-sdk`](https://github.com/matrix-org/matrix-rust-sdk), and [`livekit`](https://github.com/livekit/rust-sdks). It is under active development—expect rough edges and breaking changes.

---

## Screenshots

<p align="center">
  <img src="docs/screenshots/main-chat.png" alt="Ratrix main chat view in 3-pane monochrome layout" width="100%" />
</p>

| Voice & Screenshare Stage | Settings & Audio Routing |
| :---: | :---: |
| <img src="docs/screenshots/call-stage.png" alt="Ratrix call stage showing screenshare preview and telemetry" width="100%" /> | <img src="docs/screenshots/settings.png" alt="Ratrix settings modal showing PipeWire device selection and voice profiles" width="100%" /> |

---

## What Works Today

- **Encrypted Messaging & Spaces:** Matrix rooms, DMs (with full history backfill pagination and `[LOAD OLDER MESSAGES]`), Spaces (with MSC1772 channel ordering, `restricted` join rules, live `m.space.child`/`m.space.parent` sync, and Space invites), Public Room Directory (`/publicRooms` local and federated search), message forwarding (text + decrypt/re-encrypt media), threads, replies, reactions, edits, redactions, encrypted file/image attachments, zoomable Image Lightbox, and `16 kHz` WAV voice notes via `matrix-sdk` (`vodozemac` Olm/Megolm). Uses MSC4186 Sliding Sync when supported by the homeserver (for faster warm startup), with `/sync` v2 fallback.
- **Composer, Search, Presence, Moderation & Security:** Per-room message drafts, `Ctrl+V` clipboard image paste, file drag-and-drop staging, active-room `@mention` autocomplete, typing indicators, smart read receipts, in-room search (`Ctrl+F`), pinned messages, inline audio playback (`WAV`, `FLAC`, `Ogg Opus`, `Ogg Vorbis`, `MP3`), Matrix server-saved profile status (`Online`, `Do Not Disturb`, `Invisible`), granular `m.room.power_levels` editor, PL Mute/Unmute, bulk redaction, pending invite revocation, ban/unban list (with Space cascade unban), ignore/unignore, `history_visibility`, `guest_access`, `knock`/`knock_restricted` join requests, and `m.room.server_acl` with self-lockout protection.
- **Avatars, Auth, Verification & Local Cache:** Built-in universal avatar converter (`PNG`, `JPEG`, `WebP`, `BMP`, `ICO`, `TGA`, `PNM`, `QOI`, `SVG`, animated `GIF`/`WebP`) with live previews and `mxc://` avatar rendering across profiles, rooms, Spaces, and sidebars; OAuth 2.0 / MAS browser login and username/password login, interactive SAS emoji/decimal verification, Secret Storage (4S) key backup/restore/reset, passphrase-encrypted E2EE room key export/import, cross-signing device status, and active session management. Session state is stored in an encrypted SQLite database; private room media uses an OS-keyring-encrypted disk cache or an optional RAM-only mode.
- **Custom Emojis & Stickers:** MSC2545 image packs with Space inheritance, `:shortcode:` autocomplete, picker, and pack manager.
- **MatrixRTC Voice, Dual-App Screenshare, Selective Audio & Soundboard:** Group and DM voice/screenshare calls via MatrixRTC and LiveKit with per-participant 256-bit AES-GCM media encryption and key ratcheting on peer departure (requires homeserver MatrixRTC + LiveKit SFU / `lk-jwt-service` support), Discord-style active call participant lists and `[JOIN CALL]` indicators, MSC4075 + MSC4310 DM ringing with 3-tier DM hop-to-top sorting and call history cards (`MISSED CALL` / `CALL DECLINED` / `CALL ENDED` with `[CALL BACK]`), and 48 kHz harmonic call/UI cue sounds with wait-free in-call mixing and hardware-drained one-shot playback. Includes native PipeWire / WASAPI audio I/O, **Dual-App Simultaneous Screenshare** with live streamer-side layout compositor (`SideBySide`, `TopBottom`, `FocusSide`, `PictureInPicture`, `[SWAP]`, `[SOLO A/B]`) into a single outgoing video track, XDG Desktop Portal (single multi-stream Wayland picker) / X11 / WGC capture, **Per-App Selective Audio Sharing** (live-switchable Include/Exclude modes with permanent Ratrix/EasyEffects self-exclusion), viewer **Stream Zoom & Drag-Pan** (`100%–400%`, clamped drag-pan, reset HUD), pop-out screenshare window with auto-hide chrome, per-participant/per-stream (`0%–200%`) volume mixing, permission-gated group call moderation (`[MUTE IN CALL]` / `[UNMUTE IN CALL]` with distinct `MOD MUTED` / `SERVER MUTED` indicators, call-only `[DISCONNECT]` via MatrixRTC `call.member` redaction without kicking from the room, and MSC4140 delayed-leave / fallback TTL zombie cleanup; excluded in 1:1 DMs), `Balanced` (48 kHz WebRTC AEC3 default) and `Studio / Pure` voice profiles, RNNoise + Auto-VAD / Open Mic / Push-to-Talk, runtime-loaded NVIDIA NVENC (Linux & Windows) and Windows Media Foundation H.264 hardware encoders with automatic software fallback, and an MSC4577 encrypted soundboard.
- **Interface, Hotkeys & Updates:** Monochrome dark GPUI interface with restrained semantic accents and hardware-first GPU selection (plus active renderer readout in `Settings -> Graphics`), three switchable layouts (3-pane default, voice-first call stage with chat drawer, minimal command-first), configurable in-app and opt-in cross-platform **Global Hotkeys** (`Settings -> Keybindings`, Wayland `GlobalShortcuts` / X11 `XGrabKey` / Windows `RegisterHotKey`), `Ctrl+K` quick switcher, `F11` call-stage fullscreen, D-Bus / Windows toast notifications, optional system tray icon with VRAM reclamation on close-to-tray, an OS-aware plain-language "What's New" popup, and a fail-closed Ed25519 + SHA-256 in-app updater (Windows Installer, Linux standalone binary, and Linux AppImage with deferred `[RESTART NOW]`).

---

## Known Limitations

- **Linux first, Windows new (`x86_64` only):** Linux is the primary, most tested platform. Windows (`WGC` + `WASAPI`) support is new and has had far less real-world testing; Windows builds ship starting with `v0.4.0`. macOS is not supported.
- **Early beta:** Expect UI and protocol edge cases, incomplete polish, and occasional regressions.
- **Portal & PipeWire dependencies:** Screenshare and global Push-to-Talk depend on `xdg-desktop-portal` (and a compositor backend supporting `ScreenCast` / `GlobalShortcuts`) alongside PipeWire (`pipewire` + `wireplumber`).
- **Hardware video encoding:** Supports runtime-loaded **NVIDIA NVENC** (Linux & Windows) and **Windows Media Foundation H.264** (Intel QSV / AMD VCN on Windows), with automatic CPU software fallback (`OpenH264` / `libvpx`) when hardware encoding is unavailable or fails at runtime. Linux AMD/Intel GPUs without VA-API H.264 and `nouveau` fall back cleanly to software encoding.
- **No legacy 1:1 Matrix VoIP:** Voice and screenshare calls require MatrixRTC (`m.call.member` + LiveKit SFU / `lk-jwt-service`); legacy `m.call.invite` 1:1 calling is not implemented.
- **System tray availability:** Minimize-to-tray uses StatusNotifierItem and requires a desktop/compositor tray host (for example, default GNOME requires an AppIndicator extension).
- **Not security audited:** Ratrix has not undergone a third-party cryptographic or security audit (see [SECURITY.md](SECURITY.md)).

---

## Custom Themes (`colors.toml`)

Ratrix ships with its locked sharp dark monochrome (`#000000` / `#FFFFFF`) theme by default whenever no `colors.toml` file exists. To customize colors or match a wallpaper generator (Matugen, Noctalia, Wallust, Luciole), create a `colors.toml` file:

- **Linux:** `~/.config/ratrix/colors.toml` (respects `$XDG_CONFIG_HOME/ratrix/colors.toml`)
- **Windows:** `%APPDATA%\ratrix\colors.toml`
- **Custom path override:** `$RATRIX_THEME_FILE` (when set and non-empty)

```toml
[colors]
surface = "#12162b"
primary = "#677de4"
```

Changes reload live across main and popout windows while visible, pause at `0%` CPU when hidden to tray, and **deleting `colors.toml` immediately reverts to the default monochrome palette**. See [docs/THEMING.md](docs/THEMING.md) for all supported keys, contrast auto-derivation, validation limits (`<= 64 KiB` regular UTF-8 files), and full examples.

---

## Resource Usage

Rough ballpark measured on a Linux (Wayland + PipeWire + NVIDIA) test machine:

- **Idle (3 E2EE rooms, RAM-only media cache):** `199.6 MB` RSS (`48.8 MB` `Private_Dirty`), `23` threads, `35 MB` VRAM, `0.17%` steady CPU
- **Voice-only call:** `313.3 MB` RSS, `52.7 MB` VRAM (lazy CUDA initialization)
- **Active 1080p remote screenshare:** `428.4 MiB` RSS peak
- Actual memory and CPU usage vary with room count, cached media, active video streams, and whether NVENC or CPU software encoding is used.

---

## Install on Linux

### Runtime Requirements

- **Display & Portals:** Wayland or X11 session with `xdg-desktop-portal` (required for screenshare and global Push-to-Talk).
- **Audio & Video:** PipeWire (`pipewire` + `wireplumber`).
- **Graphics:** Vulkan-capable GPU driver (Mesa `RADV` / `ANV` or proprietary NVIDIA driver).
- **Keyring:** Secret Service daemon (`gnome-keyring` or `kwallet`) for encrypted session and private media storage (falls back to a local passphrase prompt if no keyring is running).
- **Optional NVIDIA NVENC:** Proprietary NVIDIA driver providing `libnvidia-encode.so.1` and `libnvcuvid.so.1` at runtime. NVENC is detected dynamically at runtime and works out of the box with both prebuilt releases and standard source builds—no special compile flags needed.

### Universal Linux Binary (`.tar.gz` from GitHub Releases)

Works on **Arch Linux / CachyOS** and other `x86_64` Linux distributions:

1. Download `ratrix-v0.5.2-x86_64-linux.tar.gz` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases).
2. Verify the archive checksum:
   ```bash
   sha256sum -c SHA256SUMS.txt
   ```
3. Extract and install into `~/.local/bin/ratrix`, `~/.local/share/applications/dev.ratrix.Ratrix.desktop`, and `~/.local/share/icons/hicolor/`:
   ```bash
   tar -xzf ratrix-v0.5.2-x86_64-linux.tar.gz
   cd ratrix-v0.5.2-x86_64-linux
   ./assets/linux/install.sh
   ```
   Future updates can be downloaded, verified, and applied directly in-app from `Settings -> General` with `[RESTART NOW]`.
4. To remove the user-local installation later:
   ```bash
   ./assets/linux/install.sh --uninstall
   ```

### AppImage (`x86_64`)

1. Download `Ratrix-v0.5.2-x86_64.AppImage` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases).
2. Verify the checksum (optional), make it executable, and run it (uses your system's Vulkan/Mesa/NVIDIA, PipeWire, and ALSA libraries, and supports signed in-app updates with `[RESTART NOW]`):
   ```bash
   sha256sum -c --ignore-missing SHA256SUMS.txt
   chmod +x Ratrix-v0.5.2-x86_64.AppImage
   ./Ratrix-v0.5.2-x86_64.AppImage
   ```

### Ubuntu / Debian (`apt` + direct `.deb`)

```bash
sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL https://m-k-b-solutions.github.io/Ratrix/apt/public.gpg | sudo gpg --dearmor -o /etc/apt/keyrings/ratrix.gpg
sudo tee /etc/apt/sources.list.d/ratrix.sources >/dev/null <<'EOF'
Types: deb
URIs: https://m-k-b-solutions.github.io/Ratrix/apt
Suites: stable
Components: main
Architectures: amd64
Signed-By: /etc/apt/keyrings/ratrix.gpg
EOF
sudo apt update && sudo apt install ratrix
```

Or download `ratrix_0.5.2_amd64.deb` from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases) and run `sudo apt install ./ratrix_0.5.2_amd64.deb`.

### Fedora (`dnf` + direct `.rpm`)

```bash
sudo dnf config-manager addrepo --from-repofile=https://m-k-b-solutions.github.io/Ratrix/rpm/ratrix.repo
sudo dnf install ratrix
```

Or download `ratrix-0.5.2-1.x86_64.rpm` from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases) and run `sudo dnf install ./ratrix-0.5.2-1.x86_64.rpm`.

---

## Install on Windows

Available starting with `v0.4.0`.

### Windows Installer (Recommended)

1. Download `ratrix-v<version>-x86_64-windows-setup.exe` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases).
2. Optionally compare `Get-FileHash <setup.exe>` against the matching line in `SHA256SUMS.txt`.
3. Run the installer. It installs **per-user by default** (`%LOCALAPPDATA%\Programs\Ratrix`, zero UAC admin prompt), with optional all-users installation, Desktop shortcut, and start-on-login tasks, registered `AppUserModelID` for toast notifications, and a clean **Apps & Features** uninstaller.

### WinGet

Once the initial `v0.4.7` manifest is published to `microsoft/winget-pkgs`:

```powershell
winget install M-K-B-Solutions.Ratrix
```

### Portable Archive (`.zip`)

1. Download `ratrix-v<version>-x86_64-pc-windows-msvc.zip` from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases).
2. Optionally compare `Get-FileHash <zip>` against the matching line in `SHA256SUMS.txt`.
3. Extract the archive and run `ratrix.exe`. To update, quit Ratrix and replace the folder with a newer release.

To build locally, install Rust (MSVC toolchain), Visual Studio Build Tools with the C++ workload and Windows SDK, CMake, and NASM, then run:

```powershell
cargo build --release -p ratrix --locked
```

`.cargo/config.toml` enables the static CRT automatically. Do not set `RUSTFLAGS`, which would override it and break the link against LiveKit.

---

## Build from Source

Install the Rust stable toolchain (`rustup`) and the native Linux build dependencies:

- **Arch Linux / CachyOS (`pacman`):**
  ```bash
  sudo pacman -S --needed base-devel pipewire dbus alsa-lib sqlite libxcb libxkbcommon libxkbcommon-x11 fontconfig pkgconf clang binutils
  ```
- **Ubuntu / Debian (`apt`):**
  ```bash
  sudo apt-get update && sudo apt-get install -y --no-install-recommends \
    build-essential libpipewire-0.3-dev libglib2.0-dev libdbus-1-dev libasound2-dev \
    libva-dev libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev \
    libfontconfig1-dev pkg-config libclang-dev binutils
  ```
- **Fedora (`dnf`):**
  ```bash
  sudo dnf install -y \
    gcc gcc-c++ pipewire-devel glib2-devel dbus-devel alsa-lib-devel sqlite-devel \
    libxcb-devel libxkbcommon-devel libxkbcommon-x11-devel fontconfig-devel \
    pkgconf-pkg-config clang-devel binutils
  ```

Clone the repository and build with locked dependencies (no special Cargo feature flags are needed):

```bash
git clone https://github.com/M-K-B-Solutions/Ratrix.git
cd Ratrix
cargo build --release -p ratrix --locked
./assets/linux/install.sh
```

---

## Workspace Structure

| Crate | Role |
| :--- | :--- |
| [`ratrix`](crates/ratrix/Cargo.toml) | Binary entrypoint: Tokio runtime, keyring session store, RTC/media bridges, GPUI launch, tray, updater |
| [`ratrix-core`](crates/ratrix-core/Cargo.toml) | `matrix-sdk` actor, state reducers, encrypted session envelope, split media cache, MSC2545 image packs |
| [`ratrix-rtc`](crates/ratrix-rtc/Cargo.toml) | MatrixRTC signalling, LiveKit AES-GCM E2EE + key ratcheting, voice profiles, MSC4577 soundboard |
| [`ratrix-media`](crates/ratrix-media/Cargo.toml) | PipeWire & XDG Portal capture, runtime GPU/encoder probing, soundboard audio decoding and mixing |
| [`ratrix-theme`](crates/ratrix-theme/Cargo.toml) | Monochrome dark grayscale palette tokens, borders, spacing, and typography |
| [`ratrix-ui`](crates/ratrix-ui/Cargo.toml) | Native GPUI views, switchable layouts, video viewport, encoder rack, and modals |

---

## Documentation & License

- [Architecture Specification](docs/SPEC.md)
- [Custom Theming (`colors.toml`)](docs/THEMING.md)
- [Contributing & Workspace Invariants](CONTRIBUTING.md)
- [Security Policy & Beta Disclaimer](SECURITY.md)
- [Code Signing Policy](CODE_SIGNING_POLICY.md)
- [Privacy Policy](PRIVACY.md)
- [Changelog](CHANGELOG.md)

Dual-licensed under **`MIT OR Apache-2.0`** ([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)). See [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) for transitive dependency licenses.
