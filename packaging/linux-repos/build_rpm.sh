#!/usr/bin/env bash
set -euo pipefail

# Build a Fedora/RHEL x86_64 .rpm package from a compiled Ratrix release binary.
# Runs rpmbuild directly when available, or inside a fedora:latest container.
# Usage: build_rpm.sh <version> [binary_path] [output_dir]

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

mkdir -p "${OUTPUT_DIR}"
ABS_BIN="$(cd "$(dirname "${BINARY_PATH}")" && pwd)/$(basename "${BINARY_PATH}")"
ABS_OUT="$(cd "${OUTPUT_DIR}" && pwd)"

if ! command -v rpmbuild >/dev/null 2>&1; then
  RUNTIME=""
  if command -v docker >/dev/null 2>&1; then
    RUNTIME="docker"
  elif command -v podman >/dev/null 2>&1; then
    RUNTIME="podman"
  else
    echo "Error: rpmbuild not found and neither docker nor podman is available" >&2
    exit 1
  fi

  exec "${RUNTIME}" run --rm \
    -v "${REPO_ROOT}:/src:ro" \
    -v "${ABS_BIN}:/tmp/ratrix-bin:ro" \
    -v "${ABS_OUT}:/out" \
    fedora:latest \
    bash -c "dnf install -y rpm-build >/dev/null && /src/packaging/linux-repos/build_rpm.sh '${VERSION}' /tmp/ratrix-bin /out"
fi

WORK_DIR="$(mktemp -d)"
trap 'rm -rf "${WORK_DIR}"' EXIT

mkdir -p "${WORK_DIR}"/{BUILD,RPMS,SOURCES,SPECS,SRPMS}

SRC_STAGE="${WORK_DIR}/ratrix-${VERSION}"
mkdir -p "${SRC_STAGE}/assets/linux" "${SRC_STAGE}/assets/icons"
install -m 0755 "${ABS_BIN}" "${SRC_STAGE}/ratrix"
install -m 0644 "${REPO_ROOT}/assets/linux/dev.ratrix.Ratrix.desktop" "${SRC_STAGE}/assets/linux/dev.ratrix.Ratrix.desktop"
install -m 0644 "${REPO_ROOT}/assets/icons/ratrix.svg" "${SRC_STAGE}/assets/icons/ratrix.svg"
for size in 16 24 32 48 64 128 256 512; do
  install -m 0644 "${REPO_ROOT}/assets/icons/ratrix-${size}.png" "${SRC_STAGE}/assets/icons/ratrix-${size}.png"
done
install -m 0644 "${REPO_ROOT}/LICENSE-MIT" "${REPO_ROOT}/LICENSE-APACHE" "${REPO_ROOT}/THIRD_PARTY_LICENSES.md" "${SRC_STAGE}/"

tar -C "${WORK_DIR}" -czf "${WORK_DIR}/SOURCES/ratrix-${VERSION}.tar.gz" "ratrix-${VERSION}"

cat > "${WORK_DIR}/SPECS/ratrix.spec" <<EOF
%global debug_package %{nil}

Name:           ratrix
Version:        ${VERSION}
Release:        1
Summary:        Pure-Rust monochrome Matrix & MatrixRTC desktop client
License:        MIT OR Apache-2.0
URL:            https://github.com/M-K-B-Solutions/Ratrix
Source0:        ratrix-%{version}.tar.gz
BuildArch:      x86_64
Requires:       dbus-libs
Requires:       pipewire-libs
Requires:       alsa-lib
Requires:       openssl-libs
Requires:       fontconfig
Requires:       libxkbcommon
Requires:       wayland-libs-client
Requires:       vulkan-loader

%description
Ratrix is a pure-Rust, 100% pure-monochrome dark desktop client for Matrix
and MatrixRTC built directly on GPUI, matrix-sdk, and livekit.

%prep
%setup -q

%install
install -Dm755 ratrix %{buildroot}%{_bindir}/ratrix
install -Dm644 assets/linux/dev.ratrix.Ratrix.desktop %{buildroot}%{_datadir}/applications/dev.ratrix.Ratrix.desktop
install -Dm644 assets/icons/ratrix.svg %{buildroot}%{_datadir}/icons/hicolor/scalable/apps/ratrix.svg
for size in 16 24 32 48 64 128 256 512; do
  install -Dm644 "assets/icons/ratrix-\${size}.png" "%{buildroot}%{_datadir}/icons/hicolor/\${size}x\${size}/apps/ratrix.png"
done
install -Dm644 THIRD_PARTY_LICENSES.md %{buildroot}%{_docdir}/ratrix/THIRD_PARTY_LICENSES.md

%files
%license LICENSE-MIT LICENSE-APACHE
%doc THIRD_PARTY_LICENSES.md
%{_bindir}/ratrix
%{_datadir}/applications/dev.ratrix.Ratrix.desktop
%{_datadir}/icons/hicolor/scalable/apps/ratrix.svg
%{_datadir}/icons/hicolor/*/apps/ratrix.png
EOF

rpmbuild --define "_topdir ${WORK_DIR}" -bb "${WORK_DIR}/SPECS/ratrix.spec"

BUILT_RPM="$(find "${WORK_DIR}/RPMS/x86_64" -name "ratrix-${VERSION}-1*.rpm" | head -n1)"
if [[ -z "${BUILT_RPM}" ]]; then
  echo "Error: expected RPM not produced in ${WORK_DIR}/RPMS/x86_64" >&2
  exit 1
fi

OUT_RPM="${ABS_OUT}/ratrix-${VERSION}-1.x86_64.rpm"
cp -f "${BUILT_RPM}" "${OUT_RPM}"
echo "Built ${OUT_RPM}"
