#!/usr/bin/env python3
"""Deterministic WinGet multi-file manifest generator for Ratrix."""

from __future__ import annotations

import argparse
import pathlib
import re
import sys
import tempfile


PACKAGE_IDENTIFIER = "M-K-B-Solutions.Ratrix"
MANIFEST_VERSION = "1.6.0"
PRODUCT_CODE = "io.github.m_k_b_solutions.Ratrix_is1"
REPO_URL = "https://github.com/M-K-B-Solutions/Ratrix"
PRIVACY_URL = f"{REPO_URL}/blob/main/PRIVACY.md"
LICENSE_URL = f"{REPO_URL}/blob/main/LICENSE-MIT"

_SEMVER_RE = re.compile(r"^\d+\.\d+\.\d+$")
_SHA256_RE = re.compile(r"^[0-9a-fA-F]{64}$")


def normalize_version(raw: str) -> str:
    """Strip an optional leading v/V and require strict MAJOR.MINOR.PATCH."""
    cleaned = raw.strip()
    if cleaned.startswith(("v", "V")):
        cleaned = cleaned[1:]
    if not _SEMVER_RE.fullmatch(cleaned):
        raise ValueError(
            f"Invalid release version '{raw}': expected strict MAJOR.MINOR.PATCH (no prerelease suffix)."
        )
    return cleaned


def normalize_sha256(raw: str) -> str:
    """Validate a 64-character hex SHA-256 digest and return uppercase hex."""
    cleaned = raw.strip()
    if not _SHA256_RE.fullmatch(cleaned):
        raise ValueError(
            f"Invalid SHA-256 digest '{raw}': expected exactly 64 hexadecimal characters."
        )
    return cleaned.upper()


def installer_filename(version: str) -> str:
    """Return the Windows Inno Setup asset filename matching release.yml."""
    ver = normalize_version(version)
    return f"ratrix-v{ver}-x86_64-windows-setup.exe"


def extract_sha256_from_sums(sums_text: str, filename: str) -> str:
    """Extract and normalize the SHA-256 digest for `filename` from SHA256SUMS.txt."""
    for line in sums_text.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        parts = stripped.split(None, 1)
        if len(parts) != 2:
            continue
        digest, name = parts[0], parts[1].lstrip("*")
        if name == filename:
            return normalize_sha256(digest)
    raise ValueError(f"No SHA-256 entry found for '{filename}' in checksum file.")


def render_manifests(version: str, sha256: str) -> dict[str, str]:
    """Render the version, installer, and en-US defaultLocale WinGet 1.6.0 manifests."""
    ver = normalize_version(version)
    digest = normalize_sha256(sha256)
    filename = installer_filename(ver)
    installer_url = f"{REPO_URL}/releases/download/v{ver}/{filename}"
    release_notes_url = f"{REPO_URL}/releases/tag/v{ver}"

    version_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.version.{MANIFEST_VERSION}.schema.json\n"
        f"PackageIdentifier: {PACKAGE_IDENTIFIER}\n"
        f"PackageVersion: {ver}\n"
        "DefaultLocale: en-US\n"
        "ManifestType: version\n"
        f"ManifestVersion: {MANIFEST_VERSION}\n"
    )

    installer_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.installer.{MANIFEST_VERSION}.schema.json\n"
        f"PackageIdentifier: {PACKAGE_IDENTIFIER}\n"
        f"PackageVersion: {ver}\n"
        "Platform:\n"
        "  - Windows.Desktop\n"
        "MinimumOSVersion: 10.0.0.0\n"
        "InstallerType: inno\n"
        "UpgradeBehavior: install\n"
        "AppsAndFeaturesEntries:\n"
        "  - DisplayName: Ratrix\n"
        "    Publisher: M-K-B-Solutions\n"
        f"    ProductCode: {PRODUCT_CODE}\n"
        "    InstallerType: inno\n"
        "Installers:\n"
        "  - Architecture: x64\n"
        "    Scope: user\n"
        f"    InstallerUrl: {installer_url}\n"
        f"    InstallerSha256: {digest}\n"
        "    InstallerSwitches:\n"
        "      Custom: /CURRENTUSER\n"
        "  - Architecture: x64\n"
        "    Scope: machine\n"
        f"    InstallerUrl: {installer_url}\n"
        f"    InstallerSha256: {digest}\n"
        "    InstallerSwitches:\n"
        "      Custom: /ALLUSERS\n"
        "ManifestType: installer\n"
        f"ManifestVersion: {MANIFEST_VERSION}\n"
    )

    locale_yaml = (
        f"# yaml-language-server: $schema=https://aka.ms/winget-manifest.defaultLocale.{MANIFEST_VERSION}.schema.json\n"
        f"PackageIdentifier: {PACKAGE_IDENTIFIER}\n"
        f"PackageVersion: {ver}\n"
        "PackageLocale: en-US\n"
        "Publisher: M-K-B-Solutions\n"
        f"PublisherUrl: {REPO_URL}\n"
        f"PublisherSupportUrl: {REPO_URL}/issues\n"
        f"PrivacyUrl: {PRIVACY_URL}\n"
        "PackageName: Ratrix\n"
        f"PackageUrl: {REPO_URL}\n"
        "License: MIT OR Apache-2.0\n"
        f"LicenseUrl: {LICENSE_URL}\n"
        "ShortDescription: Pure-Rust, monochrome Matrix & MatrixRTC desktop client built with GPUI.\n"
        f"ReleaseNotesUrl: {release_notes_url}\n"
        "Tags:\n"
        "  - matrix\n"
        "  - matrixrtc\n"
        "  - livekit\n"
        "  - e2ee\n"
        "  - rust\n"
        "  - gpui\n"
        "  - chat\n"
        "  - voice\n"
        "ManifestType: defaultLocale\n"
        f"ManifestVersion: {MANIFEST_VERSION}\n"
    )

    return {
        f"{PACKAGE_IDENTIFIER}.yaml": version_yaml,
        f"{PACKAGE_IDENTIFIER}.installer.yaml": installer_yaml,
        f"{PACKAGE_IDENTIFIER}.locale.en-US.yaml": locale_yaml,
    }


def write_manifests(out_root: pathlib.Path, version: str, sha256: str) -> pathlib.Path:
    """Write rendered manifests under `<out_root>/manifests/m/M-K-B-Solutions/Ratrix/<version>/`."""
    ver = normalize_version(version)
    target_dir = out_root / "manifests" / "m" / "M-K-B-Solutions" / "Ratrix" / ver
    target_dir.mkdir(parents=True, exist_ok=True)
    for name, content in render_manifests(ver, sha256).items():
        (target_dir / name).write_text(content, encoding="utf-8", newline="\n")
    return target_dir


def _assert_valid_yaml(name: str, text: str) -> None:
    if "\t" in text:
        raise AssertionError(f"Tab character found in {name}")
    try:
        import yaml  # type: ignore

        parsed = yaml.safe_load(text)
        if not isinstance(parsed, dict):
            raise AssertionError(f"Expected YAML mapping in {name}")
    except ModuleNotFoundError:
        for lineno, line in enumerate(text.splitlines(), 1):
            stripped = line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            indent = len(line) - len(line.lstrip(" "))
            if indent % 2 != 0 and not stripped.startswith("- "):
                raise AssertionError(f"Odd indentation in {name}:{lineno}")


def run_self_test() -> None:
    passed = 0
    sample_hash_lower = "a" * 64
    sample_hash_upper = "A" * 64

    # 1. Version normalization
    assert normalize_version("v0.4.7") == "0.4.7"
    assert normalize_version("0.4.7") == "0.4.7"
    passed += 1

    # 2. Reject prerelease and malformed versions
    for bad in ("v0.4.7-rc.1", "0.4", "0.4.7.1", "latest", ""):
        try:
            normalize_version(bad)
            raise AssertionError(f"Expected ValueError for version '{bad}'")
        except ValueError:
            passed += 1

    # 3. Reject invalid SHA-256 digests
    for bad in ("abcd", "g" * 64, "a" * 63, "a" * 65):
        try:
            normalize_sha256(bad)
            raise AssertionError(f"Expected ValueError for sha256 '{bad}'")
        except ValueError:
            passed += 1

    # 4. SHA256SUMS.txt extraction (handles both two-space and binary `*` marker)
    sums = (
        f"{'b' * 64}  ratrix-v0.4.7-x86_64-linux.tar.gz\n"
        f"{sample_hash_lower} *ratrix-v0.4.7-x86_64-windows-setup.exe\n"
    )
    extracted = extract_sha256_from_sums(sums, installer_filename("v0.4.7"))
    assert extracted == sample_hash_upper
    passed += 1

    # 5. Missing checksum entry fails closed
    try:
        extract_sha256_from_sums(sums, installer_filename("v0.4.8"))
        raise AssertionError("Expected ValueError for missing checksum entry")
    except ValueError:
        passed += 1

    # 6. Render + validate YAML + write layout
    manifests = render_manifests("v0.4.7", sample_hash_lower)
    assert set(manifests) == {
        f"{PACKAGE_IDENTIFIER}.yaml",
        f"{PACKAGE_IDENTIFIER}.installer.yaml",
        f"{PACKAGE_IDENTIFIER}.locale.en-US.yaml",
    }
    for name, content in manifests.items():
        _assert_valid_yaml(name, content)
    inst = manifests[f"{PACKAGE_IDENTIFIER}.installer.yaml"]
    for tok in (
        f"ProductCode: {PRODUCT_CODE}",
        "Scope: user",
        "Custom: /CURRENTUSER",
        "Scope: machine",
        "Custom: /ALLUSERS",
        f"InstallerSha256: {sample_hash_upper}",
        f"{REPO_URL}/releases/download/v0.4.7/ratrix-v0.4.7-x86_64-windows-setup.exe",
    ):
        assert tok in inst, f"missing '{tok}' in installer manifest"

    locale = manifests[f"{PACKAGE_IDENTIFIER}.locale.en-US.yaml"]
    assert f"PrivacyUrl: {PRIVACY_URL}" in locale
    assert "License: MIT OR Apache-2.0" in locale
    passed += 1

    with tempfile.TemporaryDirectory() as tmp:
        out_dir = write_manifests(pathlib.Path(tmp), "v0.4.7", sample_hash_lower)
        assert out_dir == pathlib.Path(tmp) / "manifests/m/M-K-B-Solutions/Ratrix/0.4.7"
        for name in manifests:
            assert (out_dir / name).is_file()
    passed += 1

    print(f"generate_manifests.py --self-test: ALL PASSED ({passed}/{passed})")


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Generate WinGet 1.6.0 manifests for Ratrix."
    )
    parser.add_argument(
        "--self-test", action="store_true", help="Run deterministic self-tests."
    )
    parser.add_argument("--version", help="Release version (e.g. 0.4.7 or v0.4.7).")
    digest_group = parser.add_mutually_exclusive_group()
    digest_group.add_argument("--sha256", help="Installer SHA-256 hex digest.")
    digest_group.add_argument(
        "--sums-file",
        type=pathlib.Path,
        help="Path to release SHA256SUMS.txt file.",
    )
    parser.add_argument(
        "--out",
        type=pathlib.Path,
        help="Output root (e.g. path to a winget-pkgs clone).",
    )
    args = parser.parse_args()

    if args.self_test:
        run_self_test()
        return 0

    if not args.version or not args.out or not (args.sha256 or args.sums_file):
        parser.error("--version, --out, and one of --sha256 or --sums-file are required.")

    try:
        ver = normalize_version(args.version)
        if args.sha256:
            digest = normalize_sha256(args.sha256)
        else:
            sums_text = args.sums_file.read_text(encoding="utf-8")
            digest = extract_sha256_from_sums(sums_text, installer_filename(ver))
        target_dir = write_manifests(args.out, ver, digest)
    except (OSError, ValueError) as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1

    print(f"Wrote WinGet {MANIFEST_VERSION} manifests to {target_dir}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
