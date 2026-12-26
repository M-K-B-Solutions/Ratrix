## Summary

<!-- Describe what this PR changes and why. -->

## Related Issues / Spec Section

<!-- Link issues or reference `docs/SPEC.md` sections if applicable. -->

## Workspace Invariant Checklist

- [ ] **Formatting:** `cargo fmt --all -- --check` passes cleanly.
- [ ] **Lints:** `cargo clippy --workspace --all-targets -- -D warnings` passes with zero warnings.
- [ ] **Tests:** `cargo test --workspace` and `cargo test --test pipewire_webrtc_link_regression` pass cleanly.
- [ ] **Feature Isolation:** `cargo check -p ratrix-core --no-default-features` and `cargo check -p ratrix-rtc --no-default-features` pass.
- [ ] **PipeWire Dynamic Linkage (Linux):** `cargo build -p ratrix` binary passes `nm -D target/debug/ratrix | grep -E '\bU pw_init\b'`.
- [ ] **Monochrome Tokens & GPUI Rules:** All colors use `ratrix-theme::palette` (`R == G == B`) or `ratrix-theme::semantic` (`OK`/`WARN`/`DANGER`), sharp corners (`0px` default, `2px` max), zero blur/gradients/soft shadows, and compliant `.active(...)` press states.
- [ ] **Crate Isolation & Safety:** `ratrix-ui` has zero `tokio`/`matrix-sdk`/`ratrix-rtc`/`ratrix-media` deps; `unsafe_code = "forbid"` respected outside `ratrix-media`; zero `target_os = "macos"` or `cfg(unix)` gates.
- [ ] **License Hygiene:** Zero `GPL`-only, `AGPL`-only, or `LGPL`-only crates introduced (`cargo metadata --format-version 1 --locked`).
- [ ] **Privacy Hygiene:** Zero local user-home paths, access tokens, or real Matrix handles/room IDs in code, tests, or assets.
