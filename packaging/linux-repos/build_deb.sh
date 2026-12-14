#!/usr/bin/env bash
set -euo pipefail

# Build a Debian/Ubuntu .deb package from a compiled Ratrix release binary.
# Usage: build_deb.sh <version> [binary_path] [output_dir]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd "${SCRIPT_DIR}/../.." && pwd)"

RAW_VERSION="${1:?Usage: $0 <version> [binary_path] [output_dir]}"
VERSION="${RAW_VERSION#v}"
BINARY_PATH="${2:-${REPO_ROOT}/target/release/ratrix}"
OUTPUT_DIR="${3:-${REPO_ROOT}/dist}"

if [[ ! -f "${BINARY_PATH}" ]]; then
  echo "Error: ratrix binary not found at '${BINARY_PATH}'" >&2
  exit 1
fi

if ! command -v dpkg-deb >/dev/null 2>&1; then
  echo "Error: dpkg-deb is required to build .deb packages" >&2
  exit 1
fi

mkdir -p "${OUTPUT_DIR}"
STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "${STAGE_DIR}"' EXIT

PKG_ROOT="${STAGE_DIR}/ratrix_${VERSION}_amd64"
mkdir -p \
  "${PKG_ROOT}/DEBIAN" \
  "${PKG_ROOT}/usr/bin" \
  "${PKG_ROOT}/usr/share/applications" \
  "${PKG_ROOT}/usr/share/icons/hicolor/scalable/apps" \
  "${PKG_ROOT}/usr/share/doc/ratrix"

install -m 0755 "${BINARY_PATH}" "${PKG_ROOT}/usr/bin/ratrix"
install -m 0644 "${REPO_ROOT}/assets/linux/dev.ratrix.Ratrix.desktop" \
  "${PKG_ROOT}/usr/share/applications/dev.ratrix.Ratrix.desktop"
install -m 0644 "${REPO_ROOT}/assets/icons/ratrix.svg" \
  "${PKG_ROOT}/usr/share/icons/hicolor/scalable/apps/ratrix.svg"

for size in 16 24 32 48 64 128 256 512; do
  mkdir -p "${PKG_ROOT}/usr/share/icons/hicolor/${size}x${size}/apps"
  install -m 0644 "${REPO_ROOT}/assets/icons/ratrix-${size}.png" \
    "${PKG_ROOT}/usr/share/icons/hicolor/${size}x${size}/apps/ratrix.png"
done

install -m 0644 \
  "${REPO_ROOT}/LICENSE-MIT" \
  "${REPO_ROOT}/LICENSE-APACHE" \
  "${REPO_ROOT}/THIRD_PARTY_LICENSES.md" \
  "${PKG_ROOT}/usr/share/doc/ratrix/"

INSTALLED_SIZE="$(du -sk "${PKG_ROOT}/usr" | awk '{print $1}')"

cat > "${PKG_ROOT}/DEBIAN/control" <<EOF
Package: ratrix
Version: ${VERSION}
Section: net
Priority: optional
Architecture: amd64
Installed-Size: ${INSTALLED_SIZE}
Maintainer: M-K-B Solutions <releases@ratrix.dev>
Homepage: https://github.com/M-K-B-Solutions/Ratrix
Depends: libc6, libdbus-1-3, libpipewire-0.3-0 | libpipewire-0.3-0t64, libasound2 | libasound2t64, libssl3 | libssl3t64, libfontconfig1, libxkbcommon0, libwayland-client0, libvulkan1
Description: Pure-Rust monochrome Matrix & MatrixRTC desktop client
 Ratrix is a pure-Rust, 100% pure-monochrome dark desktop client for Matrix
 and MatrixRTC built directly on GPUI, matrix-sdk, and livekit.
EOF

OUT_DEB="${OUTPUT_DIR}/ratrix_${VERSION}_amd64.deb"
dpkg-deb --root-owner-group --build "${PKG_ROOT}" "${OUT_DEB}"
echo "Built ${OUT_DEB}"
