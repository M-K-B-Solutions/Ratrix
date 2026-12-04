# Third-Party Licenses

Ratrix itself is dual-licensed under **`MIT OR Apache-2.0`** (see [LICENSE-MIT](LICENSE-MIT) and [LICENSE-APACHE](LICENSE-APACHE)).

The workspace enforces zero `GPL`-only, `AGPL`-only, or `LGPL`-only crates in its dependency graph (verified in CI via `cargo metadata --format-version 1 --locked`).

## Transitive `MPL-2.0` / `MPL-2.0+` Dependencies

Under the Mozilla Public License 2.0, modifications to MPL-licensed files remain subject to `MPL-2.0` and their upstream source remains accessible. The following transitive `MPL-2.0` / `MPL-2.0+` crates are present in the locked `v0.1.0-beta` dependency graph (`1,076` resolved packages):

| Crate | Version | SPDX License | Upstream Repository |
| :--- | :--- | :--- | :--- |
| `as_variant` | `1.3.0` | `MPL-2.0` | https://github.com/jplatte/as_variant |
| `cbindgen` | `0.28.0` | `MPL-2.0` | https://github.com/mozilla/cbindgen |
| `dwrote` | `0.11.5` | `MPL-2.0` | https://github.com/servo/dwrote-rs |
| `eyeball` | `0.8.8` | `MPL-2.0` | https://github.com/jplatte/eyeball |
| `eyeball-im` | `0.9.1` | `MPL-2.0` | https://codeberg.org/jplatte/eyeball |
| `imbl` | `7.0.2` | `MPL-2.0+` | https://github.com/jneem/imbl |
| `imbl-sized-chunks` | `0.2.0` | `MPL-2.0+` | https://github.com/jneem/imbl-sized-chunks |
| `option-ext` | `0.2.0` | `MPL-2.0` | https://github.com/soc/option-ext.git |
| `readlock` | `0.1.11` | `MPL-2.0` | https://codeberg.org/jplatte/readlock |
| `readlock-tokio` | `0.1.6` | `MPL-2.0` | https://codeberg.org/jplatte/readlock |

## Permissive Workspace Dependencies

All other third-party crates in the locked dependency tree use permissive licenses (or permissive options of dual-licensed expressions), primarily `MIT`, `Apache-2.0`, `MIT OR Apache-2.0`, `BSD-2-Clause`, `BSD-3-Clause`, `ISC`, `Zlib`, `Unicode-3.0`, `CC0-1.0`, `Unlicense`, `CDLA-Permissive-2.0`, and `BSL-1.0`. You can inspect the complete machine-readable license inventory at any time with:

```bash
cargo metadata --format-version 1 --locked
```
