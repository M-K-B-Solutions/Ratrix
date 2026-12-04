# Ratrix — Engineering & Architecture Rules

Full specification reference: @docs/SPEC.md

## Hard Invariants (NEVER Violate)
1. **Platforms:** Linux (primary: Wayland + PipeWire) and Windows (secondary: WGC + WASAPI) ONLY. Do NOT write macOS code, `#[cfg(target_os = "macos")]` branches, or ScreenCaptureKit/CoreAudio stubs.
2. **Pure Rust Only:** Single native binary (`ratrix`). Never introduce Electron, Tauri, WebViews, HTML/CSS bridges, or custom cryptography. Reuse `matrix-sdk` (`vodozemac`) and `matrix-rust-rtc` behind clean app-level traits.
3. **License Compatibility:** Workspace license is `MIT OR Apache-2.0`. Never add GPL/AGPL-only crates.
4. **Tokio / GPUI Boundary:** GPUI runs on its own foreground executor. All `matrix-sdk`, `matrix-rust-rtc`, SQLite, and network I/O MUST run on a dedicated background Tokio runtime communicating with `ratrix-ui` exclusively over bounded async channels. Never block the GPUI thread.
5. **100% Pure Monochrome Dark UI Only:** Dark mode ONLY. No light theme, no theme switcher, no colored accents, no blue/slate grays, no gradients, no blur, no soft shadows, no rounded corners above `2px`. Every color must come from `ratrix-theme` pure neutral grayscale tokens (`#000000` to `#FFFFFF`).
6. **Developer Ownership Rule:**
   - Work in small, testable vertical slices. Never dump huge untested subsystems in one turn.
   - Before writing code for a new module, briefly explain why the structs, traits, and channels are designed that way.
   - Every pure-logic module (state reducers, MSC2545 parser, MSC4577 rate limiter, encoder validation, cache policy) must ship with unit tests.
7. **Verification Gate:** Never declare a task finished until `cargo check --workspace`, `cargo test --workspace`, and `cargo clippy --workspace -- -D warnings` pass cleanly.
