<div align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/github-banner.png">
    <source media="(prefers-color-scheme: light)" srcset="assets/github-banner-light.png">
    <img alt="Ratrix — Pure-Rust Monochrome Matrix & MatrixRTC Client" src="assets/github-banner.png" width="100%">
  </picture>

  <br />
  <br />

  [![CI](https://img.shields.io/github/actions/workflow/status/M-K-B-Solutions/Ratrix/ci.yml?branch=main&style=flat-square&label=CI&color=0A0A0A&labelColor=141414)](https://github.com/M-K-B-Solutions/Ratrix/actions/workflows/ci.yml)
  [![Release](https://img.shields.io/github/v/release/M-K-B-Solutions/Ratrix?style=flat-square&label=release&color=0A0A0A&labelColor=141414)](https://github.com/M-K-B-Solutions/Ratrix/releases)
  [![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-0A0A0A?style=flat-square&labelColor=141414)](LICENSE-MIT)
  ![Linux](https://img.shields.io/badge/Linux-Wayland%2FX11%20%2B%20PipeWire-0A0A0A?style=flat-square&labelColor=141414)
  ![Windows Coming Soon](https://img.shields.io/badge/Windows-Coming%20Soon-262626?style=flat-square&labelColor=141414)
</div>

<br />

> [!IMPORTANT]
> **Release (`v0.3.2`) Status:**
> **Linux (Wayland/X11 + PipeWire)** is tested and supported today. **Windows has not been tested yet and is planned post-`v0.3.2`**—Windows release artifacts are intentionally omitted for `v0.3.2`.

**Ratrix** is a pure-Rust, 100% pure-monochrome dark desktop client for **Matrix** and **MatrixRTC** built directly on [GPUI](https://www.gpui.rs/), [`matrix-sdk`](https://github.com/matrix-org/matrix-rust-sdk), and [`livekit`](https://github.com/livekit/rust-sdks). Zero Electron, zero WebViews, zero colored chrome, and strict separation between the foreground GPUI renderer and background Tokio/cryptographic actors.

---

## Screenshots

<p align="center">
  <img src="docs/screenshots/main-chat.png" alt="Ratrix Main Chat — Layout A 3-Pane Monochrome Workspace" width="100%" />
</p>

| Voice & Screenshare Stage (Layout B) | Settings & PipeWire Audio Routing |
| :---: | :---: |
| <img src="docs/screenshots/call-stage.png" alt="Ratrix Call Stage with Live Telemetry HUD and E2EE Lock" width="100%" /> | <img src="docs/screenshots/settings.png" alt="Ratrix Settings Modal Showing PipeWire Device Selection and Voice Profiles" width="100%" /> |

---

## Core Features

### Encrypted Messaging, Spaces & Custom Media
- **E2EE Chat (`vodozemac`):** Olm/Megolm end-to-end encrypted DMs, rooms, Spaces & child room trees, threads, replies, reactions, edits, redactions, encrypted file/image attachments via `matrix-sdk` (`0.20`) and `ruma` (`0.18`), `< 1s` warm Sliding Sync (`150 ms` coalesced topology bursts, bounded member-name cache), and bounded UTD decryption retry (`[RETRY DECRYPTION]` + automatic backoff).
- **Space Management & MSC1772 Ordering:** Dedicated Space Settings modal (profile, avatar, child room management, MSC1772 lexicographical channel reordering), unified Space channel sidebar ordering, and pinned active Space on channel creation.
- **Composer Power Features:** Per-room persistent drafts with `[DRAFT]` sidebar badges, `Ctrl+V` clipboard image paste, native file drag-and-drop attachment staging tray, and `16 kHz` WAV voice-note recording with MSC3245 waveforms.
- **Presence, Read State & Mentions:** Live inbound and debounced outbound typing indicators (`m.typing`), read receipts (`m.read`) with `Seen by ...` footers, `"NEW MESSAGES"` timeline divider, `[MARK AS READ]` actions, and `@mention` autocomplete (`m.mentions`) with monochrome self-mention highlighting.
- **Room Members, Moderation & Settings:** Collapsible right-hand `Members` panel (`ADMINS` / `MODERATORS` / `MEMBERS` / `INVITED`), inline `[+ INVITE]`, power-level-gated `Message` / two-step `Kick` / two-step `Ban`, and a full Room Settings modal (profile/avatar upload, join rules, `#alias:server` management, one-way two-step E2EE activation, two-step Leave Room).
- **Search, Pins, Notifications & Utilities:** Right-hand `Search` drawer (`Ctrl+F`) with local + server fallback and jump-to-event flash highlight, `Pinned Messages` (`m.room.pinned_events`), per-room notification modes (`All` / `Mentions Only` / `Muted`), native `[SAVE]` attachment export, inline monochrome audio/voice-note player (`WAV`, `FLAC`, `Ogg Opus`, `Ogg Vorbis`, `MP3`), and hover `Copy Text` / `Copy Permalink`.
- **Authentication, E2EE Verification & Account Management:** OAuth 2.0 / MAS loopback PKCE login and legacy username/password login, interactive SAS emoji/decimal verification modal, dedicated `Settings -> Security` panel with Secret Storage (4S) key backup/restore/reset, strict cross-signing own-device status badges (`[E2EE: VERIFIED]` / `[E2EE: UNVERIFIED]`), and `Settings -> Account` (profile editing, active sessions/devices with masked UIAA password revocation, and `m.ignored_user_list` management).
- **MSC2545 Custom Emojis & Stickers:** Parses `m.room.image_pack` events with Space-level inheritance, `:shortcode:` composer autocomplete, inline/jumbo chat emoji rendering, picker, and pack manager.
- **Split Local Media Cache (`SplitMediaCache`):** Strict two-tier caching policy—bounded plain LRU disk cache for public reusable assets (MSC2545 emojis/stickers, MSC4577 soundboard clips), and an **OS-keyring-encrypted disk tier or `RamOnly` volatile LRU** (`Zeroizing<Vec<u8>>`, zero disk writes) for private room media.

### MatrixRTC Voice, Screenshare & Soundboard
- **LiveKit E2EE Calls (MSC4143 / MSC4195):** Native MatrixRTC call membership, MSC4140 delayed leave, `lk-jwt-service` OpenID token exchange, Olm `to_device` call-key distribution, and per-participant 256-bit AES-GCM media encryption via `livekit` (`0.13`) with automatic RTP `FrameCryptor` key-index ratcheting on peer departure.
- **Screenshare Encoder Rack & System Audio:** XDG Desktop Portal ScreenCast + PipeWire video & sink-monitor system audio capture (WASAPI loopback on Windows) published to a dedicated `48 kHz` stereo `SCREEN_SHARE_AUDIO` track (AEC/NS/AGC bypassed), pre-share and live mid-share audio toggles, remote `[AUDIO]` badges, codec selector (`VP8`, `VP9`, `AV1`, `H.264`), resolution (`720p`, `1080p`, `1440p`, native), FPS (`15`, `30`, `60`), max bitrate, simulcast toggle, hardware-aware Linux NVIDIA `NVENC` H.264 / `VA-API` / software fallback, and deterministic zero-leak PipeWire/portal/LiveKit teardown with GPUI preview eviction.
- **Pure Voice, Per-Stream Mixer & `0 ms` Deafen:** `Studio / Pure` (48 kHz fullband Opus with AGC/NS bypassed) and `Balanced` voice profiles, VAD / Open Mic / XDG GlobalShortcuts Push-to-Talk, lock-free `0%–200%` per-user and per-stream (`Voice` & `Screenshare Audio`) volume mixer with independent local mute and persistent preferences, automatic audio device hot-fallback on disconnects, and instant `0 ms` Deafen silence.
- **MSC4577 Encrypted Soundboard:** Reliable `m.soundboard.play` triggers with fail-closed rejection of unencrypted packets in encrypted calls, off-thread audio decoding, lock-free `rtrb` local mixing, `-1.0 dBFS` brickwall peak limiter, per-user mute, and per-sender token-bucket anti-spam rate limiting.

### Monochrome GPUI Design System
- **100% Pure Neutral Grayscale (`R == G == B`):** 12 locked tokens from `#000000` to `#FFFFFF` rendered natively via `gpui` (`0.3`), `0px` sharp corners (`2px` max), zero blur, zero gradients, and zero soft shadows.
- **Three Switchable Layouts & Global Quick Switcher (`Ctrl+K`):** Layout A (Discord-style 3-pane spatial shell with direct `DIRECT MESSAGES` section, nested voice channel participants, docked `Voice Connected` bar, compact room header with `[...]` overflow menu, and auto-collapsing Call Stage), Layout B (voice-first call stage + collapsible chat drawer), Layout C (zero-sidebar command-first), and a global `Ctrl+K` Quick Switcher with `@`/`#`/`!`/`*` prefix filters, fuzzy ranking, recency history, and safe voice-channel activation.

---

## Measured Linux Footprint

Profiled on Linux (Wayland + PipeWire) with `scripts/perf_profile.py` and `scripts/ratrix_live_audit.py`:

| Metric | Measured Baseline |
| :--- | :--- |
| **Warm Sliding Sync (`scripts/ratrix_live_audit.py`)** | **`< 1s`** |
| **NVENC H.264 GPU Encoder Load (`SHARING_SAMPLING`)** | **`~9%`** |
| **Idle RSS (3 E2EE rooms, `RamOnly` cache)** | **`~162 MB`** |
| **Peak RSS (1080p screenshare active)** | **`~413 MB`** |
| **Post-Call Reclaimed RSS (`malloc_trim(0)`)** | **`~254 MB`** |
| **Screenshare Teardown Latency** | **`7 ms`** |
| **Leaked PipeWire Nodes (`U pw_init` dynamic linking)** | **`0`** |
| **Process Exit (`SIGINT` teardown)** | **Clean graceful exit (`0` forced kills)** |

---

## Install on Linux

### Runtime Requirements (Linux)
- **Display & Portals:** Wayland or X11 desktop session with `xdg-desktop-portal` (required for screenshare capture and global Push-to-Talk).
- **Audio & Video:** PipeWire (`pipewire` + `wireplumber`) for voice I/O, screenshare video, and system audio loopback.
- **Graphics:** Vulkan-capable GPU driver (Mesa `RADV` / `ANV` or proprietary NVIDIA Vulkan driver) for GPUI rendering.
- **Keyring:** Secret Service daemon (`gnome-keyring` or `kwallet`) for encrypted session and private media storage.
- **Optional NVIDIA NVENC:** Proprietary NVIDIA driver (`libcuda` / `libnvcuvid`, loaded dynamically at runtime; pre-built Linux release binaries ship with NVENC enabled).

### Flatpak (Flathub)

```bash
flatpak install flathub io.github.m_k_b_solutions.Ratrix
flatpak run io.github.m_k_b_solutions.Ratrix
```

### Ubuntu / Debian (`apt`)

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

Or download `ratrix_0.3.2_amd64.deb` directly from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases) and run `sudo apt install ./ratrix_0.3.2_amd64.deb`.

### Fedora (`dnf`)

```bash
sudo dnf config-manager addrepo --from-repofile=https://m-k-b-solutions.github.io/Ratrix/rpm/ratrix.repo
sudo dnf install ratrix
```

Or download `ratrix-0.3.2-1.x86_64.rpm` directly from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases) and run `sudo dnf install ./ratrix-0.3.2-1.x86_64.rpm`.

### NixOS (`nix run`)

```bash
nix run github:M-K-B-Solutions/Ratrix
```

Or add `github:M-K-B-Solutions/Ratrix` as a flake input and reference `ratrix.packages.x86_64-linux.default`.

### Universal Binary (`.tar.gz`)

1. Download `ratrix-v0.3.2-x86_64-linux.tar.gz` and `SHA256SUMS.txt` from [GitHub Releases](https://github.com/M-K-B-Solutions/Ratrix/releases).
2. Verify the archive checksum:
   ```bash
   sha256sum -c SHA256SUMS.txt
   ```
3. Extract and run the zero-sudo user-local installer (`~/.local/bin/ratrix`, `~/.local/share/applications/dev.ratrix.Ratrix.desktop`, and hicolor icons from `assets/icons/`):
   ```bash
   tar -xzf ratrix-v0.3.2-x86_64-linux.tar.gz
   cd ratrix-v0.3.2-x86_64-linux
   ./assets/linux/install.sh
   ```
4. To remove the user-local installation later:
   ```bash
   ./assets/linux/install.sh --uninstall
   ```

### Arch / CachyOS (AUR — coming soon)

> [!NOTE]
> Optional: AUR `ratrix-bin` publishing is wired in CI and will be available once AUR package registration reopens.

```bash
paru -S ratrix-bin
# or: yay -S ratrix-bin
```

### Option 2 — Build from Source

Install the Rust stable toolchain (`rustup`) and the native Linux system dependencies first:

- **Arch Linux / CachyOS (`pacman`):**
  ```bash
  sudo pacman -S --needed base-devel pipewire dbus alsa-lib sqlite libxcb libxkbcommon libxkbcommon-x11 fontconfig pkgconf clang binutils
  ```
- **Ubuntu / Debian (`apt`):**
  ```bash
  sudo apt-get update && sudo apt-get install -y --no-install-recommends \
    libpipewire-0.3-dev libglib2.0-dev libdbus-1-dev libasound2-dev libsqlite3-dev \
    libxcb1-dev libxkbcommon-dev libxkbcommon-x11-dev libfontconfig1-dev \
    pkg-config libclang-dev binutils
  ```
- **Fedora (`dnf`):**
  ```bash
  sudo dnf install -y \
    gcc gcc-c++ pipewire-devel glib2-devel dbus-devel alsa-lib-devel sqlite-devel \
    libxcb-devel libxkbcommon-devel libxkbcommon-x11-devel fontconfig-devel \
    pkgconf-pkg-config clang-devel binutils
  ```

Clone and build with locked dependencies (compiles cleanly out of the box without `CUDA_HOME` using software / VA-API encoders):

```bash
git clone https://github.com/M-K-B-Solutions/Ratrix.git
cd Ratrix
cargo build --release -p ratrix --locked
./assets/linux/install.sh
```

#### Optional: Enable Linux NVIDIA NVENC Hardware Encoding

To compile with NVIDIA NVENC hardware encoding support on Linux, set `CUDA_HOME` to a directory containing NVIDIA `cuda_cudart` headers (either a local CUDA toolkit installation or the `cuda_cudart` header archive used in `.github/workflows/release.yml`) before running `cargo build`:

```bash
mkdir -p /tmp/cuda-headers
curl -fsSL "https://developer.download.nvidia.com/compute/cuda/redist/cuda_cudart/linux-x86_64/cuda_cudart-linux-x86_64-12.8.90-archive.tar.xz" \
  | tar -xJ --strip-components=1 -C /tmp/cuda-headers
CUDA_HOME=/tmp/cuda-headers cargo build --release -p ratrix --locked
```

#### Windows (Experimental — Source Only)

Pre-built Windows binaries are intentionally omitted for `v0.3.1` because Windows (`WGC + WASAPI`) has not been formally tested yet. To experiment with building from source on Windows, install the Rust `x86_64-pc-windows-msvc` toolchain and Visual Studio C++ Build Tools (Desktop development with C++), then run:

```powershell
git clone https://github.com/M-K-B-Solutions/Ratrix.git
cd Ratrix
cargo build --release -p ratrix --locked
```

> [!NOTE]
> An Arch Linux AUR package (`ratrix-bin`) and tested Windows (`WGC + WASAPI`) release builds are planned post-`v0.3.0`.

---

## Workspace Architecture

Ratrix enforces strict compile-time boundaries across 6 workspace crates. `ratrix-ui` has zero dependencies on `tokio`, `matrix-sdk`, `ratrix-rtc`, or `ratrix-media`, and `[workspace.lints.rust]` sets `unsafe_code = "forbid"` everywhere except bounded OS/FFI interop in `ratrix-media` (`unsafe_code = "deny"`).

| Crate | Responsibility | `unsafe_code` | UI / Runtime Isolation |
| :--- | :--- | :--- | :--- |
| [`ratrix`](crates/ratrix/Cargo.toml) | Thin binary entrypoint: Tokio runtime, session keyring store, RTC host bridge, GPUI boot, tray | `forbid` | Wires core/RTC/media channels into `ratrix-ui` |
| [`ratrix-core`](crates/ratrix-core/Cargo.toml) | `AppState` reducers, `MatrixBackend` trait, `matrix-sdk` actor, `SessionEnvelopeV2`, `SplitMediaCache`, MSC2545 | `forbid` | Pure logic builds with `--no-default-features` |
| [`ratrix-rtc`](crates/ratrix-rtc/Cargo.toml) | MatrixRTC (MSC4143/MSC4195), LiveKit AES-GCM E2EE + key ratcheting, voice profiles, MSC4577 soundboard | `forbid` | Pure validation/rate-limiter builds with `--no-default-features` |
| [`ratrix-media`](crates/ratrix-media/Cargo.toml) | PipeWire + XDG Portal capture, GPU/encoder probe (`VA-API`/`NVENC`), soundboard decoder/mixer, `malloc_trim` | `deny` | Isolated OS/FFI media crate |
| [`ratrix-theme`](crates/ratrix-theme/Cargo.toml) | 12 locked `R == G == B` grayscale color tokens, borders, spacing, typography | `forbid` | Zero external dependencies |
| [`ratrix-ui`](crates/ratrix-ui/Cargo.toml) | Raw GPUI views, Layouts A/B/C, `VideoViewport`, encoder rack, soundboard pad grid | `forbid` | Strictly isolated from `tokio`, `matrix-sdk`, `ratrix-rtc`, `ratrix-media` |

---

## Roadmap

- Tested Windows (`WGC + WASAPI`) release builds and automated Windows CI/release packaging.
- Arch Linux AUR (`ratrix-bin`) packaging.
- Native GPU zero-copy video surface upgrade for `VideoViewport`.
- Additional post-beta Matrix & MatrixRTC polish driven by community testing (see [docs/SPEC.md](docs/SPEC.md) for the full design specification).

---

## Documentation & Policies

- [Architecture Specification](docs/SPEC.md)
- [Contributing & Workspace Invariants](CONTRIBUTING.md)
- [Security Policy & Beta Disclaimer](SECURITY.md)
- [Changelog](CHANGELOG.md)

## License

Ratrix is dual-licensed under **`MIT OR Apache-2.0`**:

- [LICENSE-MIT](LICENSE-MIT)
- [LICENSE-APACHE](LICENSE-APACHE)
- [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md) (lists all transitive `MPL-2.0` / `MPL-2.0+` crates and workspace license inventory)
