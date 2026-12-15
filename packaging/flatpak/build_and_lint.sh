#!/usr/bin/env bash
set -euo pipefail

# Build io.github.m_k_b_solutions.Ratrix with Flathub's AppStream compose policy
# and run all flatpak-builder-lint checks (manifest, appstream, builddir, repo).
#
# flatpak-builder 1.4.12+ defaults to --compose-url-policy=partial, which emits
# AppStream 1.2 relative media paths under <components media_baseurl="..."> and
# triggers appstream-remote-icon-not-mirrored + appstream-external-screenshot-url
# in flatpak-builder-lint. Flathub's flathub-build passes --compose-url-policy=full
# alongside --mirror-screenshots-url=https://dl.flathub.org/media.
#
# Usage: packaging/flatpak/build_and_lint.sh [--print-commands]

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
APP_ID="io.github.m_k_b_solutions.Ratrix"
MANIFEST="${APP_ID}.yml"
METAINFO="${APP_ID}.metainfo.xml"
MEDIA_BASE_URL="https://dl.flathub.org/media"
PRINT_ONLY=0

if [[ "${1:-}" == "--print-commands" ]]; then
  PRINT_ONLY=1
elif [[ -n "${1:-}" ]]; then
  echo "Usage: $0 [--print-commands]" >&2
  exit 2
fi

BUILD_CMD=(
  flatpak run org.flatpak.Builder
  --force-clean
  --sandbox
  --user
  --install-deps-from=flathub
  --ccache
  "--mirror-screenshots-url=${MEDIA_BASE_URL}"
  --compose-url-policy=full
  --repo=repo
  --state-dir=.flatpak-builder
  builddir
  "${MANIFEST}"
)

LINT_MANIFEST_CMD=(flatpak run --command=flatpak-builder-lint org.flatpak.Builder manifest "${MANIFEST}")
LINT_APPSTREAM_CMD=(flatpak run --command=flatpak-builder-lint org.flatpak.Builder appstream "${METAINFO}")
LINT_BUILDDIR_CMD=(flatpak run --command=flatpak-builder-lint org.flatpak.Builder builddir builddir)
LINT_REPO_CMD=(flatpak run --command=flatpak-builder-lint org.flatpak.Builder repo repo)

if [[ "${PRINT_ONLY}" -eq 1 ]]; then
  printf '%s\n' \
    "${BUILD_CMD[*]}" \
    "${LINT_MANIFEST_CMD[*]}" \
    "${LINT_APPSTREAM_CMD[*]}" \
    "${LINT_BUILDDIR_CMD[*]}" \
    "${LINT_REPO_CMD[*]}"
  exit 0
fi

cd "${SCRIPT_DIR}"
rm -rf repo

"${BUILD_CMD[@]}"
"${LINT_MANIFEST_CMD[@]}"
"${LINT_APPSTREAM_CMD[@]}"
"${LINT_BUILDDIR_CMD[@]}"
"${LINT_REPO_CMD[@]}"

echo "Flatpak build and all flatpak-builder-lint checks PASSED (manifest, appstream, builddir, repo)."
