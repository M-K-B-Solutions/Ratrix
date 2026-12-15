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
  trap 'gpgconf --kill gpg-agent >/dev/null 2>&1 || true; rm -rf "${GNUPGHOME}"' EXIT

  RAW_KEY_FILE="${GNUPGHOME}/raw.key"
  CLEAN_KEY_FILE="${GNUPGHOME}/clean.key"
  DECODED_KEY_FILE="${GNUPGHOME}/decoded.key"
  IMPORT_KEY_FILE="${CLEAN_KEY_FILE}"
  OLD_UMASK="$(umask)"
  umask 077

  printf '%s' "${REPO_GPG_PRIVATE_KEY}" > "${RAW_KEY_FILE}"
  chmod 600 "${RAW_KEY_FILE}"

  RAW_BYTES="$(wc -c < "${RAW_KEY_FILE}" | tr -d '[:space:]')"
  RAW_LINES="$(awk 'END{print NR}' "${RAW_KEY_FILE}")"
  CR_COUNT="$(tr -cd '\r' < "${RAW_KEY_FILE}" | wc -c | tr -d '[:space:]')"

  # Strip CRLF/CR safely before inspecting or importing.
  tr -d '\r' < "${RAW_KEY_FILE}" > "${CLEAN_KEY_FILE}"
  chmod 600 "${CLEAN_KEY_FILE}"

  BASE64_FALLBACK="no"
  BASE64_DECODE_OK="n/a"
  if ! LC_ALL=C grep -a -q -- '-----BEGIN PGP PRIVATE KEY BLOCK-----' "${CLEAN_KEY_FILE}"; then
    BASE64_FALLBACK="yes"
    if tr -d '[:space:]' < "${CLEAN_KEY_FILE}" | base64 --decode > "${DECODED_KEY_FILE}" 2>/dev/null && [[ -s "${DECODED_KEY_FILE}" ]]; then
      BASE64_DECODE_OK="yes"
      chmod 600 "${DECODED_KEY_FILE}"
      if LC_ALL=C grep -a -q -- '-----BEGIN PGP PRIVATE KEY BLOCK-----' "${DECODED_KEY_FILE}"; then
        # Decoded ASCII-armored key: strip any embedded CR bytes safely.
        tr -d '\r' < "${DECODED_KEY_FILE}" > "${CLEAN_KEY_FILE}"
        IMPORT_KEY_FILE="${CLEAN_KEY_FILE}"
      else
        # Decoded raw binary OpenPGP packets: do not alter binary bytes.
        IMPORT_KEY_FILE="${DECODED_KEY_FILE}"
      fi
    else
      BASE64_DECODE_OK="no"
      rm -f "${DECODED_KEY_FILE}"
    fi
  fi

  HAS_BEGIN="no"
  HAS_END="no"
  BLANK_AFTER_BEGIN="n/a"
  HAS_PUBLIC_BEGIN="no"

  if LC_ALL=C grep -a -q -- '-----BEGIN PGP PRIVATE KEY BLOCK-----' "${IMPORT_KEY_FILE}"; then
    HAS_BEGIN="yes"
    # Ensure a trailing newline on ASCII-armored input for strict gpg parsers.
    printf '\n' >> "${IMPORT_KEY_FILE}"
    BLANK_AFTER_BEGIN="$(awk '
      /-----BEGIN PGP PRIVATE KEY BLOCK-----/ { in_hdr = 1; next }
      in_hdr {
        if ($0 == "") { found = 1; exit 0 }
        if ($0 ~ /^[A-Za-z0-9-]+:[[:space:]]/) { next }
        found = 0; exit 0
      }
      END { if (found) print "yes"; else print "no" }
    ' "${IMPORT_KEY_FILE}")"
  fi
  if LC_ALL=C grep -a -q -- '-----END PGP PRIVATE KEY BLOCK-----' "${IMPORT_KEY_FILE}"; then
    HAS_END="yes"
  fi
  if LC_ALL=C grep -a -q -- '-----BEGIN PGP PUBLIC KEY BLOCK-----' "${IMPORT_KEY_FILE}"; then
    HAS_PUBLIC_BEGIN="yes"
  fi

  print_gpg_diagnostics() {
    echo "GPG key diagnostics (metadata only, zero key content): raw_bytes=${RAW_BYTES} raw_lines=${RAW_LINES} cr_count=${CR_COUNT} has_begin=${HAS_BEGIN} has_end=${HAS_END} blank_after_begin=${BLANK_AFTER_BEGIN} base64_fallback=${BASE64_FALLBACK} base64_decode_ok=${BASE64_DECODE_OK} has_public_begin=${HAS_PUBLIC_BEGIN}" >&2
  }

  print_gpg_diagnostics

  GPG_ARGS=(--batch --yes --pinentry-mode loopback)
  if [[ -n "${REPO_GPG_PASSPHRASE:-}" ]]; then
    PASSPHRASE_FILE="${GNUPGHOME}/passphrase"
    printf '%s' "${REPO_GPG_PASSPHRASE}" | tr -d '\r' > "${PASSPHRASE_FILE}"
    chmod 600 "${PASSPHRASE_FILE}"
    GPG_ARGS+=(--passphrase-file "${PASSPHRASE_FILE}")
  fi

  if ! gpg "${GPG_ARGS[@]}" --import "${IMPORT_KEY_FILE}"; then
    echo "Error: gpg --import failed for REPO_GPG_PRIVATE_KEY." >&2
    print_gpg_diagnostics
    rm -f "${RAW_KEY_FILE}" "${CLEAN_KEY_FILE}" "${DECODED_KEY_FILE}"
    exit 1
  fi
  rm -f "${RAW_KEY_FILE}" "${CLEAN_KEY_FILE}" "${DECODED_KEY_FILE}"

  if ! gpg --batch --list-secret-keys --with-colons | grep -q '^sec:'; then
    echo "Error: GPG import completed but no secret key is available in GNUPGHOME (check whether a public key was supplied instead of a private key)." >&2
    print_gpg_diagnostics
    exit 1
  fi

  umask "${OLD_UMASK}"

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
