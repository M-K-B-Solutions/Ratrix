#!/usr/bin/env bash
set -euo pipefail

# Render PKGBUILD + .SRCINFO for ratrix-bin and optionally push to AUR.
# Usage: update_aur.sh <version> <sha256> [--render-only <dir>]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
TEMPLATE="${SCRIPT_DIR}/PKGBUILD.template"

RAW_VERSION="${1:?Usage: $0 <version> <sha256> [--render-only <dir>]}"
PKGVER="${RAW_VERSION#v}"
SHA256="${2:?Usage: $0 <version> <sha256> [--render-only <dir>]}"

RENDER_ONLY_DIR=""
if [[ "${3:-}" == "--render-only" ]]; then
  RENDER_ONLY_DIR="${4:?--render-only requires an output directory}"
fi

if [[ ! "${SHA256}" =~ ^[0-9a-fA-F]{64}$ ]]; then
  echo "Error: invalid SHA-256 '${SHA256}'" >&2
  exit 1
fi

render_srcinfo_fallback() {
  local pkgver="$1"
  local sha256="$2"
  cat <<EOF
pkgbase = ratrix-bin
	pkgdesc = Pure-Rust, monochrome Matrix & MatrixRTC desktop client built with GPUI
	pkgver = ${pkgver}
	pkgrel = 1
	url = https://github.com/M-K-B-Solutions/Ratrix
	arch = x86_64
	license = MIT
	license = Apache-2.0
	depends = dbus
	depends = pipewire
	depends = alsa-lib
	depends = openssl
	depends = fontconfig
	depends = libxkbcommon
	depends = wayland
	depends = vulkan-icd-loader
	provides = ratrix
	conflicts = ratrix
	source = https://github.com/M-K-B-Solutions/Ratrix/releases/download/v${pkgver}/ratrix-v${pkgver}-x86_64-linux.tar.gz
	sha256sums = ${sha256}

pkgname = ratrix-bin
EOF
}

render_files() {
  local out_dir="$1"
  mkdir -p "${out_dir}"
  sed \
    -e "s/__PKGVER__/${PKGVER}/g" \
    -e "s/__SHA256__/${SHA256}/g" \
    "${TEMPLATE}" > "${out_dir}/PKGBUILD"

  if command -v makepkg >/dev/null 2>&1 && [[ "$(id -u)" -ne 0 ]]; then
    (cd "${out_dir}" && makepkg --printsrcinfo > .SRCINFO)
  else
    render_srcinfo_fallback "${PKGVER}" "${SHA256}" > "${out_dir}/.SRCINFO"
  fi
}

if [[ -n "${RENDER_ONLY_DIR}" ]]; then
  render_files "${RENDER_ONLY_DIR}"
  echo "Rendered PKGBUILD and .SRCINFO in ${RENDER_ONLY_DIR}"
  exit 0
fi

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "${WORK_DIR}"' EXIT

AUR_REPO="ssh://aur@aur.archlinux.org/ratrix-bin.git"
git clone "${AUR_REPO}" "${WORK_DIR}/aur"
render_files "${WORK_DIR}/aur"

cd "${WORK_DIR}/aur"
if git diff --quiet && [[ -z "$(git ls-files --others --exclude-standard)" ]]; then
  echo "AUR ratrix-bin is already up to date at ${PKGVER}."
  exit 0
fi

git config user.name "Ratrix Release Bot"
git config user.email "releases@ratrix.dev"
git add PKGBUILD .SRCINFO
git commit -m "Update ratrix-bin to ${PKGVER}"
git push origin HEAD:master
echo "Published ratrix-bin ${PKGVER} to AUR."
