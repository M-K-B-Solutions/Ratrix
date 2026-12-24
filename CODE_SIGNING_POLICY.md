# Code Signing Policy

> **Current Status:** Official Ratrix Windows binaries are **currently unsigned**. This policy documents the governance, build provenance, and privacy controls prepared for applying to [SignPath Foundation](https://signpath.org/) free open-source code signing (`SignPath.io`). It takes effect once approved and wired into `.github/workflows/release.yml`.

## Publisher & Certificate

- Once approved, free code signing will be provided by **SignPath.io**, using a certificate issued by the **SignPath Foundation**.
- Because the certificate is issued to the SignPath Foundation, Windows will display **SignPath Foundation** as the verified publisher.

## Scope (What Is Signed)

Only official release artifacts built from tagged commits on `main` by the public `.github/workflows/release.yml` workflow will be submitted for signing:

- `ratrix.exe` (Windows release binary)
- `ratrix-v<version>-x86_64-windows-setup.exe` (Inno Setup installer)

The following are **not** signed under this policy:

- Local builds produced on developer workstations
- Unmerged pull-request or dry-run artifacts
- Third-party system or GPU driver libraries loaded from the host OS

## Build Process & Key Custody

- All signed binaries are built transparently on GitHub-hosted runners (`windows-latest`) via `.github/workflows/release.yml` using `cargo build --release -p ratrix --locked`.
- Private signing keys are stored exclusively inside SignPath's **HSM** (Hardware Security Module). Maintainers never hold, export, or access private signing keys, and no local signing is performed.
- Independently of Windows Authenticode signing, `.github/workflows/release.yml` also supports detached Ed25519 signing of `SHA256SUMS.txt` (`SHA256SUMS.txt.sig` via `packaging/signing/sign_checksums.py`, gated on `RELEASE_ED25519_PRIVATE_KEY` and `RATRIX_RELEASE_PUBLIC_KEY_B64`). In-app updates fail closed whenever the key is unpinned or verification fails (`ed25519_dalek::VerifyingKey::verify_strict` + SHA-256 + TOCTOU re-verify).

## Team Roles & MFA

- **Committers & Reviewers:** `@M-K-B-Solutions` — maintains the repository, reviews pull requests (including external contributions), and oversees CI/release workflows.
- **Approvers:** `@M-K-B-Solutions` — manually reviews and approves every official release signing request in the SignPath dashboard before a signature is issued.
- Multi-factor authentication (**MFA**) is required on GitHub and SignPath accounts for all committers, reviewers, and approvers.

## Open-Source & License Compliance

- Ratrix is dual-licensed under **MIT OR Apache-2.0** (see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)).
- No proprietary closed-source binaries are bundled. CI enforces a license audit over `cargo metadata --format-version 1 --locked` rejecting GPL/AGPL/LGPL-only or unlicensed crates.

## Privacy Policy

Ratrix contains no telemetry, analytics, crash-reporting services, or advertising SDKs. Aside from user-configured Matrix homeserver and MatrixRTC/LiveKit SFU connections, the only automatic outbound request is an optional, opt-out update check against GitHub Releases (`auto_check_updates`, throttled to once every 24 hours).

See [PRIVACY.md](PRIVACY.md) for the complete disclosure of network activity and local storage.
