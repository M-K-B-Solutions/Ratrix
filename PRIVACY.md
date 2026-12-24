# Privacy Policy

Ratrix is an open-source, self-directed Matrix and MatrixRTC desktop client. It contains **no telemetry, no analytics, no advertising SDKs, and no third-party crash-reporting service**.

## Network Connections

Ratrix only makes outbound network requests in the following cases:

1. **Matrix Homeserver (User-Selected):**
   When you sign in, Ratrix connects strictly to the Matrix homeserver (and its configured OAuth 2.0 / MAS issuer, if used) that you choose, using HTTPS (Sliding Sync / `/sync` v2).
2. **MatrixRTC / LiveKit SFU & `lk-jwt-service` (User-Initiated):**
   Only when you join a voice or screenshare call does Ratrix connect to the MatrixRTC focus (`lk-jwt-service`) and LiveKit SFU advertised by your homeserver/room.
3. **Optional Update Check (Opt-Out):**
   - Endpoint: `https://api.github.com/repos/M-K-B-Solutions/Ratrix/releases/latest`
   - Behavior: Enabled by default (`auto_check_updates = true`), delayed 15 seconds after startup, and throttled to at most once every 24 hours using local `ETag` / `If-None-Match` caching.
   - Data sent: Standard HTTPS request headers and `User-Agent: ratrix/<version>`. No Matrix user IDs, device IDs, room IDs, or hardware identifiers are included.
   - How to disable: Open `Settings -> General` and turn off automatic update checks (sets `auto_check_updates = false` in local preferences).

## Local Storage

- **Session & Matrix State:** Stored locally in an encrypted SQLite database and `SessionEnvelopeV2` (`ratrix_session.enc`), encrypted with `StoreCipher` (`XChaCha20-Poly1305` + `PBKDF2-HMAC-SHA256`) using a passphrase stored in the OS keyring (`Secret Service` / `KWallet` on Linux, Windows Credential Manager on Windows).
- **Media Cache:** Public reusable assets (custom emojis/stickers, soundboard clips) are cached on disk; private room media uses either an OS-keyring-encrypted disk cache or optional RAM-only mode (`Zeroizing` in-memory cache with zero disk writes).
- **Logs:** Rotating diagnostic logs are written locally only. Access tokens, credentials, and media keys are redacted (`[REDACTED]`). Logs are never uploaded automatically.

## Contact

For privacy or security questions, please open an issue at [github.com/M-K-B-Solutions/Ratrix/issues](https://github.com/M-K-B-Solutions/Ratrix/issues) or review [SECURITY.md](SECURITY.md) for private vulnerability reporting.
