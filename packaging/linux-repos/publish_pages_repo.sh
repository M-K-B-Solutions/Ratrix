#!/usr/bin/env bash
set -euo pipefail

# Generate a static APT + DNF repository tree for GitHub Pages (gh-pages).
# Usage: publish_pages_repo.sh <dist_dir> <pages_dir>
# Optional env:
#   REPO_GPG_PRIVATE_KEY  ASCII-armored GPG private key for signing APT/DNF metadata
#   REPO_GPG_PASSPHRASE   Optional passphrase for the GPG key
#   REPO_BASE_URL         Base URL (default: https://m-k-b-solutions.github.io/Ratrix)

DIST_DIR="${1:?Usage: $0 <dist_dir> <pages_dir>}"
PAGES_DIR="${2:?Usage: $0 <dist_dir> <pages_dir>}"
REPO_BASE_URL="${REPO_BASE_URL:-https://m-k-b-solutions.github.io/Ratrix}"

DEB_FILE="$(find "${DIST_DIR}" -maxdepth 1 -name 'ratrix_*_amd64.deb' | sort -V | tail -n1)"
RPM_FILE="$(find "${DIST_DIR}" -maxdepth 1 -name 'ratrix-*.x86_64.rpm' | sort -V | tail -n1)"

if [[ -z "${DEB_FILE}" ]]; then
  echo "Error: no .deb package found in '${DIST_DIR}'" >&2
  exit 1
fi
if [[ -z "${RPM_FILE}" ]]; then
  echo "Error: no .rpm package found in '${DIST_DIR}'" >&2
  exit 1
fi

rm -rf "${PAGES_DIR}"
mkdir -p \
  "${PAGES_DIR}/apt/pool/main/r/ratrix" \
  "${PAGES_DIR}/apt/dists/stable/main/binary-amd64" \
  "${PAGES_DIR}/rpm/packages"

cp -fL "${DEB_FILE}" "${PAGES_DIR}/apt/pool/main/r/ratrix/"
cp -fL "${RPM_FILE}" "${PAGES_DIR}/rpm/packages/"

# --- APT metadata ---
(
  cd "${PAGES_DIR}/apt"
  dpkg-scanpackages --multiversion pool/ > dists/stable/main/binary-amd64/Packages
  gzip -9c dists/stable/main/binary-amd64/Packages > dists/stable/main/binary-amd64/Packages.gz

  apt-ftparchive \
    -o APT::FTPArchive::Release::Origin="Ratrix" \
    -o APT::FTPArchive::Release::Label="Ratrix" \
    -o APT::FTPArchive::Release::Suite="stable" \
    -o APT::FTPArchive::Release::Codename="stable" \
    -o APT::FTPArchive::Release::Architectures="amd64" \
    -o APT::FTPArchive::Release::Components="main" \
    release dists/stable > dists/stable/Release
)

cat > "${PAGES_DIR}/apt/ratrix.sources" <<EOF
Types: deb
URIs: ${REPO_BASE_URL}/apt
Suites: stable
Components: main
Architectures: amd64
Signed-By: /etc/apt/keyrings/ratrix.gpg
EOF

# --- DNF / RPM metadata ---
createrepo_c "${PAGES_DIR}/rpm"

cat > "${PAGES_DIR}/rpm/ratrix.repo" <<EOF
[ratrix]
name=Ratrix Repository
baseurl=${REPO_BASE_URL}/rpm
enabled=1
gpgcheck=1
repo_gpgcheck=1
gpgkey=${REPO_BASE_URL}/apt/public.gpg
EOF

# --- GPG Signing (when REPO_GPG_PRIVATE_KEY is provided) ---
if [[ -n "${REPO_GPG_PRIVATE_KEY:-}" ]]; then
  GNUPGHOME="$(mktemp -d)"
  export GNUPGHOME
  chmod 700 "${GNUPGHOME}"
  trap 'rm -rf "${GNUPGHOME}"' EXIT

  printf '%s\n' "${REPO_GPG_PRIVATE_KEY}" | gpg --batch --import

  GPG_ARGS=(--batch --yes --pinentry-mode loopback)
  if [[ -n "${REPO_GPG_PASSPHRASE:-}" ]]; then
    GPG_ARGS+=(--passphrase "${REPO_GPG_PASSPHRASE}")
  fi

  gpg "${GPG_ARGS[@]}" --armor --export > "${PAGES_DIR}/apt/public.gpg"
  gpg "${GPG_ARGS[@]}" --detach-sign --armor \
    -o "${PAGES_DIR}/apt/dists/stable/Release.gpg" \
    "${PAGES_DIR}/apt/dists/stable/Release"
  gpg "${GPG_ARGS[@]}" --clearsign \
    -o "${PAGES_DIR}/apt/dists/stable/InRelease" \
    "${PAGES_DIR}/apt/dists/stable/Release"
  gpg "${GPG_ARGS[@]}" --detach-sign --armor \
    -o "${PAGES_DIR}/rpm/repodata/repomd.xml.asc" \
    "${PAGES_DIR}/rpm/repodata/repomd.xml"
else
  echo "REPO_GPG_PRIVATE_KEY not set; skipping GPG signing."
fi

# --- Monochrome landing page ---
cat > "${PAGES_DIR}/index.html" <<EOF
<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>Ratrix Linux Packages (APT &amp; DNF)</title>
  <style>
    :root { color-scheme: dark; }
    * { box-sizing: border-box; border-radius: 0; }
    body {
      margin: 0;
      padding: 2rem 1rem;
      background: #000000;
      color: #e5e5e5;
      font-family: ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace;
      line-height: 1.5;
    }
    main { max-width: 760px; margin: 0 auto; }
    h1, h2 { color: #ffffff; font-weight: 600; margin-top: 2rem; }
    h1 { margin-top: 0; border-bottom: 1px solid #262626; padding-bottom: 0.75rem; }
    pre {
      background: #0a0a0a;
      border: 1px solid #262626;
      padding: 1rem;
      overflow-x: auto;
      color: #d4d4d4;
    }
    a { color: #ffffff; }
  </style>
</head>
<body>
  <main>
    <h1>RATRIX // LINUX PACKAGE REPOSITORY</h1>
    <p>Signed APT and DNF packages for <strong>Ratrix</strong> (x86_64 Linux).</p>

    <h2>Ubuntu / Debian (APT)</h2>
    <pre>sudo install -d -m 0755 /etc/apt/keyrings
curl -fsSL ${REPO_BASE_URL}/apt/public.gpg | sudo gpg --dearmor -o /etc/apt/keyrings/ratrix.gpg
curl -fsSL ${REPO_BASE_URL}/apt/ratrix.sources | sudo tee /etc/apt/sources.list.d/ratrix.sources &gt;/dev/null
sudo apt update &amp;&amp; sudo apt install ratrix</pre>

    <h2>Fedora (DNF)</h2>
    <pre>sudo dnf config-manager addrepo --from-repofile=${REPO_BASE_URL}/rpm/ratrix.repo
sudo dnf install ratrix</pre>

    <p><a href="https://github.com/M-K-B-Solutions/Ratrix">GitHub Repository</a></p>
  </main>
</body>
</html>
EOF

# Ensure no symlinks exist in the generated site directory (actions/upload-pages-artifact rejects symlinks).
SYMLINKS="$(find "${PAGES_DIR}" -type l)"
if [[ -n "${SYMLINKS}" ]]; then
  echo "Error: symlinks found in '${PAGES_DIR}':" >&2
  echo "${SYMLINKS}" >&2
  exit 1
fi

echo "Generated APT/DNF pages repository at ${PAGES_DIR}"
