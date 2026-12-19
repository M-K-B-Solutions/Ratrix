#!/usr/bin/env bash
set -euo pipefail

# Zero-sudo user-local Linux installer for Ratrix.
#
# Dual mode:
#   * Local:  run from an extracted release tarball or a repository checkout that
#             contains a 'ratrix' binary (or target/release/ratrix).
#   * Remote: when no local binary is found (e.g. `curl -fsSL <raw url> | bash`),
#             or when --remote / --version / RATRIX_VERSION is given, download the
#             Linux release archive from GitHub Releases, verify its SHA-256 against
#             SHA256SUMS.txt, and install from the extracted archive.
#
# Test/override environment variables:
#   RATRIX_VERSION               release tag to install (e.g. v0.4.0); default: latest
#   RATRIX_RELEASE_API_URL       override the GitHub release metadata JSON URL
#   RATRIX_RELEASE_ARCHIVE_URL   override the archive URL (skips the API query)
#   RATRIX_RELEASE_CHECKSUM_URL  override the checksum file URL
#                                (default: SHA256SUMS.txt next to the archive)

REPO_SLUG="M-K-B-Solutions/Ratrix"
RELEASE_API_BASE="https://api.github.com/repos/${REPO_SLUG}/releases"

BIN_DIR="${HOME}/.local/bin"
DATA_DIR="${XDG_DATA_HOME:-${HOME}/.local/share}"
APPS_DIR="${DATA_DIR}/applications"
ICON_THEME_DIR="${DATA_DIR}/icons/hicolor"

BIN_TARGET="${BIN_DIR}/ratrix"
DESKTOP_TARGET="${APPS_DIR}/dev.ratrix.Ratrix.desktop"
SVG_TARGET="${ICON_THEME_DIR}/scalable/apps/ratrix.svg"
ICON_SIZES=(16 24 32 48 64 128 256 512)

usage() {
    cat <<EOF
Usage: install.sh [--remote] [--version <tag>] [--skip-checksum] | --uninstall | --help

Install or uninstall Ratrix for the current user (no sudo required).

Installed locations:
  Binary:   ${BIN_TARGET}
  Desktop:  ${DESKTOP_TARGET}
  SVG icon: ${SVG_TARGET}
  PNGs:     ${ICON_THEME_DIR}/<size>x<size>/apps/ratrix.png (16..512)

Options:
  --remote           Force downloading the release archive from GitHub Releases
  --version <tag>    Install a specific release tag (implies --remote)
  --skip-checksum    Do not verify the archive SHA-256 (not recommended)
  --uninstall        Remove the user-local Ratrix binary, desktop entry, and icons
  -h, --help         Show this help message and exit
EOF
}

refresh_desktop_caches() {
    if command -v update-desktop-database >/dev/null 2>&1 && [[ -d "${APPS_DIR}" ]]; then
        update-desktop-database "${APPS_DIR}" >/dev/null 2>&1 || true
    fi
    if command -v gtk-update-icon-cache >/dev/null 2>&1 && [[ -d "${ICON_THEME_DIR}" ]]; then
        gtk-update-icon-cache -f -t "${ICON_THEME_DIR}" >/dev/null 2>&1 || true
    fi
}

do_uninstall() {
    rm -f "${BIN_TARGET}" "${DESKTOP_TARGET}" "${SVG_TARGET}"
    for size in "${ICON_SIZES[@]}"; do
        rm -f "${ICON_THEME_DIR}/${size}x${size}/apps/ratrix.png"
    done
    refresh_desktop_caches
    echo "Ratrix user-local installation removed."
}

find_first_existing() {
    local candidate
    for candidate in "$@"; do
        if [[ -e "${candidate}" ]]; then
            printf '%s\n' "${candidate}"
            return 0
        fi
    done
    return 1
}

STAGE_DIR=""
TMP_BIN=""

cleanup() {
    [[ -n "${TMP_BIN}" ]] && rm -f "${TMP_BIN}"
    [[ -n "${STAGE_DIR}" ]] && rm -rf "${STAGE_DIR}"
    return 0
}

die() {
    echo "Error: $*" >&2
    exit 1
}

# Download URL ($1) to file ($2). Never reads the script's stdin.
fetch() {
    local url="$1" out="$2"
    if command -v curl >/dev/null 2>&1; then
        curl -fsSL "${url}" -o "${out}" </dev/null || die "download failed: ${url}"
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "${out}" "${url}" </dev/null || die "download failed: ${url}"
    else
        die "neither 'curl' nor 'wget' is available to download ${url}"
    fi
}

# Extract first value of a JSON string key without jq: json_field <key> <file>
json_first() {
    grep -o "\"$1\"[[:space:]]*:[[:space:]]*\"[^\"]*\"" "$2" | head -n 1 | sed 's/.*:[[:space:]]*"\(.*\)"$/\1/'
}

detect_arch() {
    local machine
    machine="$(uname -m)"
    case "${machine}" in
        x86_64|amd64) printf 'x86_64\n' ;;
        *)
            die "unsupported architecture '${machine}'. Ratrix release archives are only published for x86_64 Linux; build from source with 'cargo build --release' instead."
            ;;
    esac
}

sha256_of() {
    sha256sum "$1" | awk '{print $1}'
}

verify_checksum() {
    local archive="$1" sums="$2"
    local name expected actual
    name="$(basename "${archive}")"
    expected="$(awk -v n="${name}" '{f=$2; sub(/^\*/, "", f); if (f == n) {print $1; exit}}' "${sums}")"
    [[ -n "${expected}" ]] || die "no SHA-256 entry for '${name}' in checksum file; refusing to install."
    actual="$(sha256_of "${archive}")"
    if [[ "${expected}" != "${actual}" ]]; then
        die "SHA-256 mismatch for '${name}' (expected ${expected}, got ${actual}); refusing to install."
    fi
    echo "SHA-256 verified for ${name}"
}

# Sets REMOTE_ROOT to the extracted release directory.
fetch_release() {
    command -v tar >/dev/null 2>&1 || die "'tar' is required."
    if [[ "${SKIP_CHECKSUM}" != "1" ]]; then
        command -v sha256sum >/dev/null 2>&1 || die "'sha256sum' is required (or pass --skip-checksum)."
    fi
    local arch
    arch="$(detect_arch)"

    STAGE_DIR="$(mktemp -d "${TMPDIR:-/tmp}/ratrix-install.XXXXXX")"

    local archive_url="${RATRIX_RELEASE_ARCHIVE_URL:-}"
    local checksum_url="${RATRIX_RELEASE_CHECKSUM_URL:-}"

    if [[ -z "${archive_url}" ]]; then
        local api_url="${RATRIX_RELEASE_API_URL:-}"
        if [[ -z "${api_url}" ]]; then
            if [[ -n "${REQUESTED_VERSION}" ]]; then
                api_url="${RELEASE_API_BASE}/tags/${REQUESTED_VERSION}"
            else
                api_url="${RELEASE_API_BASE}/latest"
            fi
        fi
        echo "Querying release metadata: ${api_url}"
        fetch "${api_url}" "${STAGE_DIR}/release.json"
        local tag
        tag="$(json_first tag_name "${STAGE_DIR}/release.json")"
        [[ -n "${tag}" ]] || die "could not determine release tag from ${api_url}"
        local archive_name="ratrix-${tag}-${arch}-linux.tar.gz"
        archive_url="$(grep -o '"browser_download_url"[[:space:]]*:[[:space:]]*"[^"]*"' "${STAGE_DIR}/release.json" \
            | sed 's/.*"\(https\?:[^"]*\|file:[^"]*\)"$/\1/' \
            | grep "/${archive_name}\$" | head -n 1 || true)"
        [[ -n "${archive_url}" ]] || die "release ${tag} has no asset named '${archive_name}'."
        if [[ -z "${checksum_url}" ]]; then
            checksum_url="$(grep -o '"browser_download_url"[[:space:]]*:[[:space:]]*"[^"]*"' "${STAGE_DIR}/release.json" \
                | sed 's/.*"\(https\?:[^"]*\|file:[^"]*\)"$/\1/' \
                | grep '/SHA256SUMS.txt$' | head -n 1 || true)"
        fi
    fi
    if [[ -z "${checksum_url}" ]]; then
        checksum_url="${archive_url%/*}/SHA256SUMS.txt"
    fi

    local archive="${STAGE_DIR}/$(basename "${archive_url}")"
    echo "Downloading ${archive_url}"
    fetch "${archive_url}" "${archive}"

    if [[ "${SKIP_CHECKSUM}" == "1" ]]; then
        echo "WARNING: skipping SHA-256 verification (--skip-checksum)." >&2
    else
        fetch "${checksum_url}" "${STAGE_DIR}/SHA256SUMS.txt"
        verify_checksum "${archive}" "${STAGE_DIR}/SHA256SUMS.txt"
    fi

    mkdir -p "${STAGE_DIR}/extract"
    tar -xzf "${archive}" -C "${STAGE_DIR}/extract" </dev/null || die "failed to extract ${archive}"

    REMOTE_ROOT=""
    local cand
    for cand in "${STAGE_DIR}/extract" "${STAGE_DIR}"/extract/*/; do
        if [[ -f "${cand%/}/ratrix" ]]; then
            REMOTE_ROOT="${cand%/}"
            break
        fi
    done
    [[ -n "${REMOTE_ROOT}" ]] || die "extracted archive does not contain a 'ratrix' binary."
}

# install_files <bin_src> <desktop_src> <icons_dir>
install_files() {
    local bin_src="$1" desktop_src="$2" icons_dir="$3"

    [[ -f "${bin_src}" ]] || die "missing binary '${bin_src}'."
    [[ -f "${desktop_src}" ]] || die "could not find 'dev.ratrix.Ratrix.desktop'."
    [[ -f "${icons_dir}/ratrix.svg" ]] || die "could not locate Ratrix icon assets (ratrix.svg / ratrix-<size>.png)."
    local size
    for size in "${ICON_SIZES[@]}"; do
        [[ -f "${icons_dir}/ratrix-${size}.png" ]] || die "missing icon asset '${icons_dir}/ratrix-${size}.png'."
    done

    # Atomic replace: write a sibling temp file and rename over the target so a
    # running ratrix never hits ETXTBSY ("Text file busy").
    mkdir -p "${BIN_DIR}"
    TMP_BIN="${BIN_DIR}/.ratrix.new.$$"
    install -m 0755 "${bin_src}" "${TMP_BIN}"
    mv -f "${TMP_BIN}" "${BIN_TARGET}"
    TMP_BIN=""

    install -Dm644 "${desktop_src}" "${DESKTOP_TARGET}"
    local escaped_bin
    escaped_bin="$(printf '%s' "${BIN_TARGET}" | sed 's/[&|\\]/\\&/g')"
    sed -i "s|^Exec=ratrix$|Exec=${escaped_bin}|" "${DESKTOP_TARGET}"
    install -Dm644 "${icons_dir}/ratrix.svg" "${SVG_TARGET}"
    for size in "${ICON_SIZES[@]}"; do
        install -Dm644 "${icons_dir}/ratrix-${size}.png" "${ICON_THEME_DIR}/${size}x${size}/apps/ratrix.png"
    done

    refresh_desktop_caches

    local version_line="unknown version"
    if [[ -x "${BIN_TARGET}" ]]; then
        version_line="$("${BIN_TARGET}" --version 2>/dev/null </dev/null | head -n 1 || true)"
        [[ -n "${version_line}" ]] || version_line="unknown version"
    fi

    echo "Installed Ratrix to ${BIN_TARGET} (${version_line})"
    echo "Installed desktop entry to ${DESKTOP_TARGET}"
    echo "Installed hicolor icons to ${ICON_THEME_DIR}"

    if command -v pgrep >/dev/null 2>&1 && pgrep -x ratrix >/dev/null 2>&1; then
        echo ""
        echo "Ratrix is currently running. Restart it to use the updated version."
    fi

    case ":${PATH:-}:" in
        *":${BIN_DIR}:"*) ;;
        *)
            echo ""
            echo "Note: ${BIN_DIR} is not currently in your \$PATH."
            echo "Add it to launch 'ratrix' from your shell:"
            echo "  export PATH=\"${BIN_DIR}:\$PATH\""
            ;;
    esac

    if [[ -f /etc/NIXOS ]]; then
        echo ""
        echo "NixOS detected: prebuilt dynamically linked binaries require an FHS or nix-ld runtime."
        echo "Run with steam-run-free:"
        echo "  nix run nixpkgs#steam-run-free -- ${BIN_TARGET}"
        echo "Or enable programs.nix-ld with: dbus, pipewire, vulkan-loader, wayland, libxkbcommon."
    fi
}

# Try to locate a local binary. Prints "<bin>|<desktop>|<icons>" on success.
# Never touches BASH_SOURCE unless it names a real file (stdin-safe).
find_local_install() {
    local script_dir="" src="${BASH_SOURCE[0]:-}"
    if [[ -n "${src}" && -f "${src}" ]]; then
        script_dir="$(cd "$(dirname "${src}")" && pwd)"
    fi

    local bin_src="" candidate
    local -a bin_candidates=()
    if [[ -n "${script_dir}" ]]; then
        bin_candidates=("./ratrix" "${script_dir}/ratrix" "${script_dir}/../../ratrix" \
            "${script_dir}/../../target/release/ratrix" "${script_dir}/../../target/debug/ratrix")
    fi
    for candidate in "${bin_candidates[@]+"${bin_candidates[@]}"}"; do
        if [[ -f "${candidate}" ]]; then
            bin_src="${candidate}"
            break
        fi
    done
    [[ -n "${bin_src}" ]] || return 1

    local desktop_src=""
    for candidate in \
        "${script_dir}/dev.ratrix.Ratrix.desktop" \
        "./dev.ratrix.Ratrix.desktop" \
        "./assets/linux/dev.ratrix.Ratrix.desktop" \
        "${script_dir}/assets/linux/dev.ratrix.Ratrix.desktop"; do
        if [[ -f "${candidate}" ]]; then
            desktop_src="${candidate}"
            break
        fi
    done

    local icons_dir="" dir_candidate
    for dir_candidate in \
        "${script_dir}/../icons" \
        "./assets/icons" \
        "./icons" \
        "${script_dir}/icons" \
        "."; do
        if [[ -f "${dir_candidate}/ratrix.svg" ]]; then
            icons_dir="${dir_candidate}"
            break
        fi
    done

    printf '%s|%s|%s\n' "${bin_src}" "${desktop_src}" "${icons_dir}"
}

do_install() {
    local found=""
    if [[ "${FORCE_REMOTE}" != "1" ]]; then
        found="$(find_local_install || true)"
    fi

    if [[ -n "${found}" ]]; then
        local bin_src desktop_src icons_dir
        IFS='|' read -r bin_src desktop_src icons_dir <<<"${found}"
        install_files "${bin_src}" "${desktop_src}" "${icons_dir}"
        return 0
    fi

    echo "No local ratrix binary found; installing from GitHub Releases (${REPO_SLUG})."
    fetch_release
    install_files "${REMOTE_ROOT}/ratrix" \
        "${REMOTE_ROOT}/assets/linux/dev.ratrix.Ratrix.desktop" \
        "${REMOTE_ROOT}/assets/icons"
}

main() {
    FORCE_REMOTE=0
    SKIP_CHECKSUM=0
    REQUESTED_VERSION="${RATRIX_VERSION:-}"
    REMOTE_ROOT=""
    local action="install"

    [[ -z "${REQUESTED_VERSION}" ]] || FORCE_REMOTE=1
    [[ -z "${RATRIX_RELEASE_ARCHIVE_URL:-}" ]] || FORCE_REMOTE=1

    while [[ $# -gt 0 ]]; do
        case "$1" in
            --remote) FORCE_REMOTE=1 ;;
            --skip-checksum) SKIP_CHECKSUM=1 ;;
            --version)
                [[ $# -ge 2 && -n "$2" ]] || { echo "Error: --version requires a tag." >&2; usage >&2; exit 1; }
                REQUESTED_VERSION="$2"
                FORCE_REMOTE=1
                shift
                ;;
            --version=*)
                REQUESTED_VERSION="${1#--version=}"
                FORCE_REMOTE=1
                ;;
            --uninstall) action="uninstall" ;;
            -h|--help) action="help" ;;
            *)
                echo "Error: unknown option '$1'." >&2
                usage >&2
                exit 1
                ;;
        esac
        shift
    done

    trap cleanup EXIT

    case "${action}" in
        install) do_install ;;
        uninstall) do_uninstall ;;
        help) usage ;;
    esac
}

main "$@"
