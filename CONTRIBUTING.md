# Contributing to Ratrix

Thank you for your interest in contributing to Ratrix! Please read the workspace invariants and verification steps below before opening a pull request.

## Scope Notice (`v0.4.x`)

- **Linux (Wayland/X11 + PipeWire)** is the primary target for `v0.4.x`.
- **Windows (WGC + WASAPI)** is supported natively in `v0.4.x`, built and verified on MSVC in CI and release workflows. For Linux-host pre-flight checks against `x86_64-pc-windows-msvc`, use `scripts/check-windows.sh [--clippy]` (`cargo-xwin`).

---

## Hard Workspace Invariants

Every pull request must uphold these rules (enforced automatically in `.github/workflows/ci.yml`):

1. **Pure Rust & License Compatibility (`MIT OR Apache-2.0`):**
   - Never add Electron, Tauri, WebViews, HTML/CSS bridges, or custom cryptography.
   - Never introduce `GPL`-only, `AGPL`-only, or `LGPL`-only crates into the dependency graph. Any new dependency must offer a permissive license option compatible with `MIT OR Apache-2.0`.
2. **Memory Safety (`unsafe_code = "forbid"`):**
   - `[workspace.lints.rust]` enforces `unsafe_code = "forbid"` across `ratrix`, `ratrix-core`, `ratrix-rtc`, `ratrix-theme`, `ratrix-ui`, and `tests`.
   - Only `ratrix-media` permits tightly scoped `unsafe` blocks (`unsafe_code = "deny"`) for OS/FFI hardware probes and `malloc_trim(0)`. Keep `unsafe` blocks minimal, isolated, and documented with `SAFETY:` comments.
3. **Strict UI / Backend Boundary (`ratrix-ui` Isolation):**
   - `crates/ratrix-ui/Cargo.toml` must **never** depend on `tokio`, `matrix-sdk`, `ratrix-rtc`, or `ratrix-media` (across all dependency sections and target tables).
   - Never block the GPUI foreground thread. All Matrix sync, SQLite, RTC, and media I/O run on background Tokio/worker threads communicating with `ratrix-ui` exclusively over bounded async channels (`flume`).
4. **Platform Boundary (Linux & Windows Only):**
   - **Zero `target_os = "macos"` branches** and **zero `cfg(unix)` / `cfg!(unix)` gates** in `crates/` or `tests/`. Use explicit `target_os = "linux"` or `target_os = "windows"`.
5. **Technical Neo-Brutalist Monochrome Dark UI with Restrained Semantic Accents (`ratrix-theme` & `ratrix-ui`):**
   - Dark mode only. Use the 12 locked pure-grayscale tokens in `ratrix-theme::palette` (`MonoColor`, `R == G == B`, `#000000` to `#FFFFFF`): `BG_VOID`, `BG_BASE`, `BG_ELEVATED`, `BG_HOVER`, `BORDER_SUBTLE`, `BORDER_STRONG`, `BORDER_BRIGHT`, `TEXT_MUTED`, `TEXT_SECONDARY`, `TEXT_PRIMARY`, `PURE_WHITE`, `INVERT_FG`.
   - Semantic color accents are strictly scoped via `ratrix-theme::semantic` (`SemanticColor`) to three dark-first functional states only: Green (`OK`), Amber (`WARN`), and Red (`DANGER`).
   - Zero light theme, zero decorative colors outside the three semantic states, zero gradients, zero backdrop blur, zero soft shadows, and **sharp corners only** (`0px` default, `2px` absolute max).
   - **GPUI `.active(...)` rules:** Interactive buttons and toggles use GPUI's `.active(...)` state to preserve exact geometry without jarring `#FFFFFF` flashes—dimming luminance calmly on press and snapping zero-blur hard offset shadows (`2px 2px 0px`) flat (`Vec::new()`).
6. **Performance & Reclamation Rules:**
   - Do not add custom global allocators (`mimalloc`, `jemalloc`) or `mallopt(...)`.
   - Do not clone multi-MB raw video frames on hot paths or probe optional audio/GPU backends speculatively at startup.
   - Ship unit tests alongside every pure logic module (state reducers, MSC2545/MSC4577 parsers/limiters, cache policy, signalling validation).

---

## Local Verification Commands

Before pushing or opening a PR, install the Linux build prerequisites (see [README.md](README.md#build-from-source)) and run the exact CI verification suite:

```bash
# 1. Formatting check
cargo fmt --all -- --check

# 2. Pure-logic feature isolation checks
cargo check -p ratrix-core --no-default-features --locked
cargo check -p ratrix-rtc --no-default-features --locked

# 3. Strict Clippy lints
cargo clippy --workspace --all-targets --locked -- -D warnings

# 4. Unit & integration tests
cargo test --workspace --locked
cargo test --test v030_feature_matrix --locked
cargo test --test pipewire_webrtc_link_regression --locked

# 5. Dynamic PipeWire linkage verification (must print `U pw_init`)
cargo build -p ratrix --locked
nm -D target/debug/ratrix | grep -E '\bU pw_init\b'

# 6. Audit & profiler script validation
python3 -m py_compile scripts/local_test_stack.py scripts/ratrix_live_audit.py scripts/perf_profile.py scripts/ratrix_mem_probe.py scripts/validate_packaging.py
python3 scripts/local_test_stack.py --self-test
python3 scripts/ratrix_live_audit.py --self-test
python3 scripts/perf_profile.py --self-test
python3 scripts/ratrix_mem_probe.py --self-test
python3 scripts/validate_packaging.py --self-test
python3 scripts/validate_packaging.py

# 7. Optional Windows MSVC cross-check from Linux (requires cargo-xwin + llvm)
scripts/check-windows.sh --clippy
```

## Submitting a Pull Request

1. Work in small, focused vertical slices with clear commit messages.
2. Fill out every item in [the pull request template](.github/PULL_REQUEST_TEMPLATE.md).
3. Ensure zero personal local paths, tokens, or real Matrix IDs/room IDs appear in commits, tests, or screenshots.
