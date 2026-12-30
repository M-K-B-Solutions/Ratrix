# Security Policy

## Beta Security Disclaimer

Ratrix `v0.5.x` is a solo open-source release covering Linux (Wayland/X11 + PipeWire) and native Windows (WGC + WASAPI). **It has not yet undergone a formal third-party cryptographic or security audit.** While Ratrix delegates core Matrix cryptography and transport primitives to audited upstream libraries (`matrix-sdk`, `vodozemac`, `rustls`, `livekit`) and enforces strict validation boundaries in application code, please evaluate your threat model accordingly before relying on it for high-risk communications.

---

## Supported Versions

| Version | Supported |
| :--- | :--- |
| `0.5.x` | :white_check_mark: Yes |
| `<= 0.4.x` | :x: No |

---

## Security Architecture Summary

Ratrix is engineered around defense-in-depth and strict separation between UI rendering and cryptographic/network state:

- **Matrix Messaging E2EE (`vodozemac`):** Olm/Megolm end-to-end encryption, cross-signing, interactive SAS emoji/decimal verification, and Secret Storage (4S) key recovery/reset are provided by `matrix-sdk` (`0.20`) and `vodozemac`. Unverified states are surfaced explicitly (`[E2EE: UNVERIFIED]`) based on truthful own-device cross-signing state rather than hidden.
- **MatrixRTC / LiveKit Media E2EE & Key Ratcheting:** Calls use per-participant 256-bit AES-GCM media encryption over LiveKit with RTP `FrameCryptor` key-index ratcheting (`mod 16` key ring) triggered automatically whenever a participant leaves a call, re-asserted across active local RTP senders.
- **Olm Signalling & Membership Validation:** Inbound MatrixRTC encryption keys are accepted only when decrypted via Olm with an authenticated `sender_device` matching the payload `device_id` and verified against active room `m.call.member` state (`created_ts` forged-timestamp clamping included).
- **Strict Focus & SFU URL Validation:** MSC4143 focus `service_url` values and `lk-jwt-service` LiveKit SFU URLs require `https://` / `wss://`. Plaintext `http://` / `ws://` is permitted strictly on explicit loopback hosts (`localhost`, `127.0.0.1`, `[::1]`) for local development.
- **Fail-Closed MSC4577 Soundboard:** Incoming `m.soundboard.play` packets on encrypted calls are dropped fail-closed (`UnencryptedInEncryptedCall`) if delivered unencrypted or over an unreliable data channel, alongside strict `mxc://` validation, payload size bounds (`<= 1 KiB`), per-sender mute, and token-bucket rate limiting.
- **Split Local Media Cache (`SplitMediaCache`):** Public reusable assets (MSC2545 emojis/stickers, MSC4577 soundboard clips) live in a bounded plain LRU disk cache, while private room media uses either an OS-keyring-encrypted disk tier (`StoreCipher`) or `RamOnly` mode (zero disk writes; `Zeroizing<Vec<u8>>` in-memory LRU cleared on eviction or exit).
- **Encrypted Session Persistence (`SessionEnvelopeV2`):** Persisted session envelopes (`ratrix_session.enc`) are encrypted with `StoreCipher` (`XChaCha20-Poly1305` + `200,000`-iteration `PBKDF2-HMAC-SHA256`), protected by an OS-keyring passphrase (`secret-service` / `kwallet` on Linux), and written atomically via sequence-numbered temporary files with `0600` permissions and `fsync` before `rename`.
- **Secret Redaction in Diagnostics:** Token, credential, OpenID, SFU, and media-key structs implement custom redacted `Debug` formatting (`[REDACTED]`), and `scripts/perf_profile.py` scrubs bearer tokens and credentials from captured logs.
- **Memory-Safety Boundary (`unsafe_code = "forbid"`):** The workspace enables `unsafe_code = "forbid"` in root `Cargo.toml` for `ratrix`, `ratrix-core`, `ratrix-rtc`, `ratrix-theme`, `ratrix-ui`, and `tests`. Only `ratrix-media` overrides this to `unsafe_code = "deny"` for bounded OS/FFI hardware probing (`VA-API`, `NVENC`) and explicit glibc `malloc_trim(0)` heap reclamation.
- **Signed In-App Updates (Fail-Closed Ed25519 + SHA-256):** When built with `RATRIX_RELEASE_PUBLIC_KEY_B64` pinned, in-app updates (Windows Installer, Windows Portable, Linux Standalone binary, Linux AppImage) verify `SHA256SUMS.txt.sig` with `ed25519-dalek::VerifyingKey::verify_strict`, restrict download and redirect URLs to trusted HTTPS GitHub hosts, verify streamed SHA-256 digests, and re-verify the staged file digest right before apply (TOCTOU protection). Builds without a pinned signing key fail closed and direct users to manual download.

---

## Dependency Security Notes (`v0.5.x`)

- **Bundled SQLite (`libsqlite3-sys 0.39.1`):** Ratrix enables `matrix-sdk`'s `bundled-sqlite` feature in root `Cargo.toml`, so SQLite is compiled directly into the binary rather than linked dynamically against a host `libsqlite3.so`. Locked builds resolve `libsqlite3-sys 0.39.1` via `matrix-sdk-sqlite 0.20.1` (updating past `0.38.2` / `RUSTSEC-2026-0459`). Keep Ratrix itself updated to pick up SQLite security fixes.
- **Eliminated `grid` (`CVE-2026-42199`):** Upgrading to `gpui 0.3.0` and `taffy 0.16.1` completely removed the `grid` crate from `Cargo.lock`.

---

## Reporting a Vulnerability

**Please do not open public GitHub issues for security vulnerabilities.**

Report security issues privately via **GitHub Private Vulnerability Reporting** on the repository:

- https://github.com/M-K-B-Solutions/Ratrix/security/advisories/new

When reporting, please include:
1. A clear description of the vulnerability and its potential impact.
2. Steps to reproduce or a minimal proof of concept.
3. Your Ratrix version/commit, OS/Linux distribution, and desktop session (Wayland/X11).
4. Any redacted logs (ensure access tokens, recovery keys, and private room IDs are removed).

---

## Related Policies

- [Code Signing Policy](CODE_SIGNING_POLICY.md) — governance, HSM key custody, and SignPath Foundation application status.
- [Privacy Policy](PRIVACY.md) — network activity disclosure (including the opt-out update check) and local storage summary.
