---
name: verify-slice
description: Verifies a completed Ratrix vertical slice by running workspace formatting, clippy, unit tests, and architectural checks before handoff.
---

# Verify Ratrix Vertical Slice

Run these checks in order and fix any failures before reporting completion:

1. Run `cargo fmt --all -- --check` (auto-fix with `cargo fmt --all` if needed).
2. Run `cargo clippy --workspace --all-targets -- -D warnings`.
3. Run `cargo test --workspace`.
4. Audit modified files against `AGENTS.md`:
   - Confirm zero macOS `cfg` blocks or dependencies were introduced.
   - Confirm zero non-monochrome hex values (`R != G` or `G != B`) exist in `ratrix-theme` or `ratrix-ui`.
   - Confirm no blocking network/SQLite calls run on the GPUI foreground thread.
5. Output a concise 5-line explanation of the new structs/traits/channels added so the developer understands the exact architecture.
