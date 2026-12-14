#!/usr/bin/env bash
set -euo pipefail

# Zero-sudo user-local Linux installer for Ratrix.
# Works from an extracted release tarball or from the Ratrix repository root.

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
Usage: $(basename "$0") [--uninstall | --help]

Install or uninstall Ratrix for the current user (no sudo required).

Installed locations:
  Binary:   ${BIN_TARGET}
  Desktop:  ${DESKTOP_TARGET}
  SVG icon: ${SVG_TARGET}
  PNGs:     ${ICON_THEME_DIR}/<size>x<size>/apps/ratrix.png (16..512)

Options:
  --uninstall   Remove the user-local Ratrix binary, desktop entry, and icons
  -h, --help    Show this help message and exit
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

do_install() {
    local script_dir
    script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

    local bin_src
    if ! bin_src="$(find_first_existing \
        "./ratrix" \
        "${script_dir}/ratrix" \
        "${script_dir}/../../ratrix" \
        "${script_dir}/../../target/release/ratrix" \
        "${script_dir}/../../target/debug/ratrix")" || [[ ! -f "${bin_src}" ]]; then
        echo "Error: could not find the 'ratrix' binary." >&2
        echo "Run this script from an extracted release archive or build first with 'cargo build --release'." >&2
        exit 1
    fi

    local desktop_src
    if ! desktop_src="$(find_first_existing \
        "${script_dir}/dev.ratrix.Ratrix.desktop" \
        "./dev.ratrix.Ratrix.desktop" \
        "./assets/linux/dev.ratrix.Ratrix.desktop" \
        "${script_dir}/assets/linux/dev.ratrix.Ratrix.desktop")" || [[ ! -f "${desktop_src}" ]]; then
        echo "Error: could not find 'dev.ratrix.Ratrix.desktop'." >&2
        exit 1
    fi

    local icons_dir=""
    local dir_candidate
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

    if [[ -z "${icons_dir}" ]]; then
        echo "Error: could not locate Ratrix icon assets (ratrix.svg / ratrix-<size>.png)." >&2
        exit 1
    fi

    install -Dm755 "${bin_src}" "${BIN_TARGET}"
    install -Dm644 "${desktop_src}" "${DESKTOP_TARGET}"
    local escaped_bin
    escaped_bin="$(printf '%s' "${BIN_TARGET}" | sed 's/[&|\\]/\\&/g')"
    sed -i "s|^Exec=ratrix$|Exec=${escaped_bin}|" "${DESKTOP_TARGET}"
    install -Dm644 "${icons_dir}/ratrix.svg" "${SVG_TARGET}"

    for size in "${ICON_SIZES[@]}"; do
        local png_src="${icons_dir}/ratrix-${size}.png"
        if [[ ! -f "${png_src}" ]]; then
            echo "Error: missing icon asset '${png_src}'." >&2
            exit 1
        fi
        install -Dm644 "${png_src}" "${ICON_THEME_DIR}/${size}x${size}/apps/ratrix.png"
    done

    refresh_desktop_caches

    echo "Installed Ratrix to ${BIN_TARGET}"
    echo "Installed desktop entry to ${DESKTOP_TARGET}"
    echo "Installed hicolor icons to ${ICON_THEME_DIR}"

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

case "${1:-}" in
    "")
        do_install
        ;;
    --uninstall)
        if [[ $# -gt 1 ]]; then
            echo "Error: unexpected argument '$2'." >&2
            usage >&2
            exit 1
        fi
        do_uninstall
        ;;
    -h|--help)
        usage
        ;;
    *)
        echo "Error: unknown option '$1'." >&2
        usage >&2
        exit 1
        ;;
esac
