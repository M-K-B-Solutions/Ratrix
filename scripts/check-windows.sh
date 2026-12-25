#!/usr/bin/env bash
# Local Linux -> Windows (x86_64-pc-windows-msvc) pre-flight using cargo-xwin.
#
#   scripts/check-windows.sh            cargo xwin check
#   scripts/check-windows.sh --clippy   cargo xwin clippy -- -D warnings
#
# This script deliberately never sets RUSTFLAGS: .cargo/config.toml is the single source
# of truth for the MSVC target flags (+crt-static).
set -euo pipefail

TARGET="x86_64-pc-windows-msvc"

usage() {
    echo "Usage: scripts/check-windows.sh [--clippy]"
}

subcommand="check"
lint_args=()
for arg in "$@"; do
    case "${arg}" in
        --clippy)
            subcommand="clippy"
            lint_args=(-- -D warnings)
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            echo "error: unknown option '${arg}'" >&2
            usage >&2
            exit 2
            ;;
    esac
done

missing=()
have() { command -v "$1" >/dev/null 2>&1; }

if ! have cargo || ! have rustup; then
    echo "error: cargo/rustup not found. Install: sudo pacman -S rustup && rustup default stable" >&2
    exit 1
fi
if ! rustup target list --installed | grep -qx "${TARGET}"; then
    missing+=("Rust target ${TARGET}:  rustup target add ${TARGET}")
fi
if ! have cargo-xwin; then
    missing+=("cargo-xwin:  cargo install --locked cargo-xwin")
fi
if ! have clang; then
    missing+=("clang:  sudo pacman -S clang")
fi
if ! have lld-link; then
    missing+=("lld-link:  sudo pacman -S lld")
fi
# llvm-rc compiles gpui's Windows application manifest (embed-resource).
if ! have llvm-lib || ! have llvm-rc; then
    missing+=("llvm-lib / llvm-rc:  sudo pacman -S llvm")
fi
if [[ "${subcommand}" == "clippy" ]] && ! cargo clippy --version >/dev/null 2>&1; then
    missing+=("clippy:  rustup component add clippy")
fi
if ((${#missing[@]} > 0)); then
    echo "error: missing prerequisites for the Windows pre-flight:" >&2
    printf '  %s\n' "${missing[@]}" >&2
    exit 1
fi

cd "$(dirname "${BASH_SOURCE[0]}")/.."

run_xwin() {
    cargo xwin "${subcommand}" --target "${TARGET}" --all-targets --locked "$@" "${lint_args[@]}"
}

echo "==> Stage 1/2: library crates (cargo xwin ${subcommand}, ${TARGET})"
# No error handling here on purpose: any failure in this stage is fatal.
run_xwin -p ratrix-core -p ratrix-media -p ratrix-rtc -p ratrix-theme -p ratrix-ui
echo "==> Stage 1/2 passed"

echo "==> Stage 2/2: ratrix binary crate and integration tests (cargo xwin ${subcommand}, ${TARGET})"
log="$(mktemp)"
trap 'rm -f "${log}"' EXIT

status=0
run_xwin -p ratrix -p ratrix-integration-tests 2>&1 | tee "${log}" || status=$?

if ((status == 0)); then
    echo "==> Stage 2/2 passed"
    exit 0
fi

# gpui_renderer_d3d11's build.rs runs fxc.exe on Windows. On other hosts it writes placeholder
# shaders for debug builds and panics with the message below for release builds. Downgrade
# only that exact failure: it must be the sole failed build script, with no compiler errors.
esc=$'\033'
plain="$(sed "s/${esc}\[[0-9;]*[A-Za-z]//g" "${log}")"
failed_scripts="$(grep -E 'failed to run custom build command for' <<<"${plain}" || true)"
other_scripts="$(grep -v 'gpui_renderer_d3d11' <<<"${failed_scripts}" || true)"

if [[ -n "${failed_scripts}" && -z "${other_scripts}" ]] &&
    grep -qF 'compile shaders with fxc.exe, which only runs on Windows' <<<"${plain}" &&
    ! grep -qE '^error(\[E[0-9]+\]|: could not compile)' <<<"${plain}"; then
    echo >&2
    echo "warning: Stage 1 passed. Stage 2 could not run here: gpui's Windows DirectX shader" >&2
    echo "warning: build.rs requires native fxc.exe. The ratrix crate was NOT checked locally;" >&2
    echo "warning: it needs the windows-latest CI runner." >&2
    exit 0
fi

echo "error: Stage 2 failed (exit ${status}) for a reason other than missing fxc.exe" >&2
exit "${status}"
