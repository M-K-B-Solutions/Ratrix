#!/usr/bin/env python3
"""Deterministic validator for Ratrix multi-distro Linux packaging."""

from __future__ import annotations

import argparse
import base64
import gzip
import json
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET


REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent


class ValidationError(Exception):
    """Raised when a packaging check fails."""


def check_balanced_nix(text: str) -> None:
    """Check balanced braces, brackets, and non-empty flake structure."""
    brace_depth = 0
    bracket_depth = 0
    in_string = False
    in_line_comment = False
    i = 0
    n = len(text)
    while i < n:
        ch = text[i]
        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
            i += 1
            continue
        if in_string:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == '"':
                in_string = False
            i += 1
            continue
        if ch == "#":
            in_line_comment = True
            i += 1
            continue
        if ch == '"':
            in_string = True
            i += 1
            continue
        if ch == "{":
            brace_depth += 1
        elif ch == "}":
            brace_depth -= 1
        elif ch == "[":
            bracket_depth += 1
        elif ch == "]":
            bracket_depth -= 1
        if brace_depth < 0 or bracket_depth < 0:
            raise ValidationError("Unbalanced braces or brackets in flake.nix")
        i += 1
    if in_string or brace_depth != 0 or bracket_depth != 0:
        raise ValidationError("Unclosed string, brace, or bracket in flake.nix")


def validate_flake(root: pathlib.Path) -> None:
    flake_nix = root / "flake.nix"
    flake_lock = root / "flake.lock"
    if not flake_nix.is_file() or not flake_lock.is_file():
        raise ValidationError("Missing flake.nix or flake.lock")

    lock_data = json.loads(flake_lock.read_text(encoding="utf-8"))
    if lock_data.get("version", 0) < 7 or "nixpkgs" not in lock_data.get("nodes", {}):
        raise ValidationError("Invalid flake.lock structure")

    text = flake_nix.read_text(encoding="utf-8")
    check_balanced_nix(text)

    required_tokens = [
        "buildRustPackage",
        "autoPatchelfHook",
        "makeWrapper",
        "wrapProgram",
        "LIBCLANG_PATH",
        "PKG_CONFIG_PATH",
        "LD_LIBRARY_PATH",
        "packages.${system}",
        "apps.${system}.default",
        "devShells.${system}.default",
        "dbus",
        "pipewire",
        "alsa-lib",
        "openssl",
        "fontconfig",
        "freetype",
        "wayland",
        "libxkbcommon",
        "vulkan-loader",
        "libglvnd",
        "xorg.libX11",
        "xorg.libxcb",
        "xorg.libXcursor",
        "xorg.libXi",
        "xorg.libXrandr",
        "libva",
        "libdrm",
    ]
    missing = [tok for tok in required_tokens if tok not in text]
    if missing:
        raise ValidationError(f"flake.nix missing required tokens: {missing}")


def validate_bash_script(path: pathlib.Path) -> None:
    if not path.is_file():
        raise ValidationError(f"Missing script: {path}")
    res = subprocess.run(["bash", "-n", str(path)], capture_output=True, text=True)
    if res.returncode != 0:
        raise ValidationError(f"bash -n failed for {path}: {res.stderr.strip()}")


def validate_aur(root: pathlib.Path) -> None:
    template = root / "packaging/aur/PKGBUILD.template"
    updater = root / "packaging/aur/update_aur.sh"
    if not template.is_file():
        raise ValidationError("Missing packaging/aur/PKGBUILD.template")
    validate_bash_script(updater)

    tpl_text = template.read_text(encoding="utf-8")
    for required in ("pkgname=ratrix-bin", "__PKGVER__", "__SHA256__"):
        if required not in tpl_text:
            raise ValidationError(f"PKGBUILD.template missing '{required}'")

    sample_sha = "a" * 64
    with tempfile.TemporaryDirectory() as tmp:
        res = subprocess.run(
            ["bash", str(updater), "v0.3.2", sample_sha, "--render-only", tmp],
            capture_output=True,
            text=True,
        )
        if res.returncode != 0:
            raise ValidationError(f"update_aur.sh --render-only failed: {res.stderr.strip()}")

        pkgbuild = (pathlib.Path(tmp) / "PKGBUILD").read_text(encoding="utf-8")
        srcinfo = (pathlib.Path(tmp) / ".SRCINFO").read_text(encoding="utf-8")
        if "__PKGVER__" in pkgbuild or "__SHA256__" in pkgbuild:
            raise ValidationError("Rendered PKGBUILD still contains template placeholders")
        if "pkgver=0.3.2" not in pkgbuild or sample_sha not in pkgbuild:
            raise ValidationError("Rendered PKGBUILD missing expected version or sha256")
        if "pkgbase = ratrix-bin" not in srcinfo or "pkgver = 0.3.2" not in srcinfo:
            raise ValidationError("Rendered .SRCINFO missing expected metadata")


def validate_yaml_syntax(path: pathlib.Path) -> str:
    if not path.is_file():
        raise ValidationError(f"Missing YAML file: {path}")
    text = path.read_text(encoding="utf-8")
    if "\t" in text:
        raise ValidationError(f"Tab character found in YAML file: {path}")
    try:
        import yaml  # type: ignore

        yaml.safe_load(text)
    except ModuleNotFoundError:
        for lineno, line in enumerate(text.splitlines(), 1):
            stripped = line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            indent = len(line) - len(line.lstrip(" "))
            if indent % 2 != 0 and not stripped.startswith("- "):
                raise ValidationError(f"Odd indentation in {path}:{lineno}")
    except Exception as exc:
        raise ValidationError(f"YAML parse error in {path}: {exc}") from exc
    return text


FLATPAK_APP_ID = "io.github.m_k_b_solutions.Ratrix"
FLATHUB_MEDIA_BASE_URL = "https://dl.flathub.org/media"


def validate_flatpak_compose_xml(xml_text: str) -> None:
    """Validate composed AppStream catalog XML matches Flathub's full-URL mirroring rules.

    Mirrors flatpak-builder-lint's checks:
    - appstream-remote-icon-not-mirrored: every <icon type="remote"> must start with
      https://dl.flathub.org/media/ (partial URLs under media_baseurl fail the linter).
    - appstream-external-screenshot-url: screenshot <image> elements must start with
      https://dl.flathub.org/media/.
    """
    try:
        root = ET.fromstring(xml_text)
    except ET.ParseError as exc:
        raise ValidationError(f"Invalid composed AppStream XML: {exc}") from exc

    remote_icons = [
        (el.text or "").strip()
        for el in root.findall(".//icon[@type='remote']")
    ]
    unmirrored_icons = [
        url for url in remote_icons if not url.startswith(f"{FLATHUB_MEDIA_BASE_URL}/")
    ]
    if unmirrored_icons:
        raise ValidationError(
            "Composed AppStream XML triggers appstream-remote-icon-not-mirrored "
            f"(build with --compose-url-policy=full): {unmirrored_icons[0]}"
        )

    screenshots = [
        (el.text or "").strip()
        for el in root.findall(".//screenshots/screenshot/image")
    ]
    if not screenshots:
        raise ValidationError("Composed AppStream XML is missing screenshot <image> entries")
    unmirrored_screenshots = [
        url for url in screenshots if not url.startswith(f"{FLATHUB_MEDIA_BASE_URL}/")
    ]
    if unmirrored_screenshots:
        raise ValidationError(
            "Composed AppStream XML triggers appstream-external-screenshot-url "
            f"(build with --compose-url-policy=full): {unmirrored_screenshots[0]}"
        )


def validate_flatpak(root: pathlib.Path) -> None:
    desktop = root / f"packaging/flatpak/{FLATPAK_APP_ID}.desktop"
    metainfo = root / f"packaging/flatpak/{FLATPAK_APP_ID}.metainfo.xml"
    manifest = root / f"packaging/flatpak/{FLATPAK_APP_ID}.yml"

    for p in (desktop, metainfo, manifest):
        if not p.is_file():
            raise ValidationError(f"Missing Flatpak file: {p}")

    desktop_text = desktop.read_text(encoding="utf-8")
    for req in (
        "Type=Application",
        "Name=Ratrix",
        f"Icon={FLATPAK_APP_ID}",
        "Categories=Network;InstantMessaging;Chat;AudioVideo;",
        "StartupWMClass=ratrix",
    ):
        if req not in desktop_text:
            raise ValidationError(f"Desktop entry missing '{req}'")
    if shutil.which("desktop-file-validate"):
        res = subprocess.run(["desktop-file-validate", str(desktop)], capture_output=True, text=True)
        if res.returncode != 0:
            raise ValidationError(f"desktop-file-validate failed: {res.stdout} {res.stderr}")

    try:
        tree = ET.parse(metainfo)
    except ET.ParseError as exc:
        raise ValidationError(f"Invalid XML in {metainfo}: {exc}") from exc
    comp = tree.getroot()
    if comp.tag != "component" or comp.attrib.get("type") != "desktop-application":
        raise ValidationError("Metainfo root must be <component type='desktop-application'>")
    for tag in ("id", "metadata_license", "project_license", "name", "summary", "description", "releases", "content_rating"):
        if comp.find(tag) is None:
            raise ValidationError(f"Metainfo missing <{tag}>")
    if comp.findtext("id") != FLATPAK_APP_ID:
        raise ValidationError(f"Metainfo <id> must be {FLATPAK_APP_ID}")
    if comp.findtext("launchable") != f"{FLATPAK_APP_ID}.desktop":
        raise ValidationError(f"Metainfo <launchable> must be {FLATPAK_APP_ID}.desktop")
    if comp.findtext("project_license") != "MIT OR Apache-2.0":
        raise ValidationError("Metainfo <project_license> must be MIT OR Apache-2.0")
    if shutil.which("appstreamcli"):
        res = subprocess.run(["appstreamcli", "validate", "--no-net", str(metainfo)], capture_output=True, text=True)
        if res.returncode != 0:
            raise ValidationError(f"appstreamcli validate failed: {res.stdout} {res.stderr}")

    manifest_text = validate_yaml_syntax(manifest)
    validate_flatpak_manifest_text(manifest_text)

    build_lint_sh = root / "packaging/flatpak/build_and_lint.sh"
    validate_bash_script(build_lint_sh)
    dry_run = subprocess.run(
        ["bash", str(build_lint_sh), "--print-commands"],
        capture_output=True,
        text=True,
    )
    if dry_run.returncode != 0:
        raise ValidationError(f"build_and_lint.sh --print-commands failed: {dry_run.stderr.strip()}")
    for req_flag in (
        f"--mirror-screenshots-url={FLATHUB_MEDIA_BASE_URL}",
        "--compose-url-policy=full",
        "flatpak-builder-lint org.flatpak.Builder manifest",
        "flatpak-builder-lint org.flatpak.Builder appstream",
        "flatpak-builder-lint org.flatpak.Builder builddir",
        "flatpak-builder-lint org.flatpak.Builder repo",
    ):
        if req_flag not in dry_run.stdout:
            raise ValidationError(f"packaging/flatpak/build_and_lint.sh missing required invocation token '{req_flag}'")

    composed_xml_gz = root / f"packaging/flatpak/builddir/files/share/app-info/xmls/{FLATPAK_APP_ID}.xml.gz"
    if composed_xml_gz.is_file():
        with gzip.open(composed_xml_gz, "rt", encoding="utf-8") as fh:
            validate_flatpak_compose_xml(fh.read())

    updater_rs = root / "crates/ratrix/src/updater.rs"
    if not updater_rs.is_file():
        raise ValidationError("Missing crates/ratrix/src/updater.rs")
    updater_text = updater_rs.read_text(encoding="utf-8")
    if FLATPAK_APP_ID not in updater_text or "FLATPAK_ID" not in updater_text:
        raise ValidationError(f"updater.rs must reference FLATPAK_ID and fallback {FLATPAK_APP_ID}")
    if "dev.ratrix.Ratrix" in updater_text:
        raise ValidationError("updater.rs must not reference legacy dev.ratrix.Ratrix")


def validate_flatpak_manifest_text(manifest_text: str) -> None:
    for req in (
        f"id: {FLATPAK_APP_ID}",
        "runtime: org.freedesktop.Platform",
        "runtime-version: '26.08'",
        "sdk: org.freedesktop.Sdk",
        "--socket=wayland",
        "--socket=fallback-x11",
        "--device=dri",
        "--share=network",
        "--share=ipc",
        "--filesystem=xdg-run/pipewire-0",
        "--talk-name=org.freedesktop.secrets",
        "--talk-name=org.freedesktop.Notifications",
        "$FLATPAK_DEST/share/licenses/$FLATPAK_ID/ratrix/",
        "x-checker-data:",
        "type: json",
    ):
        if req not in manifest_text:
            raise ValidationError(f"Flatpak manifest missing '{req}'")

    if re.search(r"runtime-version:\s*['\"]?24\.08['\"]?", manifest_text):
        raise ValidationError("Flatpak manifest must not target EOL runtime-version '24.08'")
    if "--talk-name=org.freedesktop.portal." in manifest_text:
        raise ValidationError(
            "Flatpak manifest must not include forbidden '--talk-name=org.freedesktop.portal.*' (finish-args-portal-talk-name)"
        )

    sha_match = re.search(r"^\s*sha256:\s*([0-9a-fA-F]+)\s*$", manifest_text, re.MULTILINE)
    if not sha_match or len(sha_match.group(1)) != 64:
        raise ValidationError("Flatpak manifest archive source must have a 64-hex-character sha256 field")
    if sha_match.group(1) == "0" * 64:
        print(
            "WARNING: Flatpak manifest sha256 is still an all-zeros placeholder; update with published release SHA-256 before Flathub submission.",
            file=sys.stderr,
        )


def validate_linux_repos(root: pathlib.Path) -> None:
    deb_sh = root / "packaging/linux-repos/build_deb.sh"
    rpm_sh = root / "packaging/linux-repos/build_rpm.sh"
    pages_sh = root / "packaging/linux-repos/publish_pages_repo.sh"

    for s in (deb_sh, rpm_sh, pages_sh):
        validate_bash_script(s)

    deb_text = deb_sh.read_text(encoding="utf-8")
    for dep in (
        "libc6",
        "libdbus-1-3",
        "libpipewire-0.3-0 | libpipewire-0.3-0t64",
        "libasound2 | libasound2t64",
        "libssl3 | libssl3t64",
        "libfontconfig1",
        "libxkbcommon0",
        "libwayland-client0",
        "libvulkan1",
    ):
        if dep not in deb_text:
            raise ValidationError(f"build_deb.sh missing Depends '{dep}'")

    rpm_text = rpm_sh.read_text(encoding="utf-8")
    for req in (
        "dbus-libs",
        "pipewire-libs",
        "alsa-lib",
        "openssl-libs",
        "fontconfig",
        "libxkbcommon",
        "wayland-libs-client",
        "vulkan-loader",
    ):
        if req not in rpm_text:
            raise ValidationError(f"build_rpm.sh missing Requires '{req}'")

    pages_text = pages_sh.read_text(encoding="utf-8")
    for tok in (
        "dpkg-scanpackages",
        "apt-ftparchive",
        "createrepo_c",
        "Release.gpg",
        "InRelease",
        "repomd.xml.asc",
        "ratrix.repo",
        "ratrix.sources",
        "Types: deb",
        "Signed-By: /etc/apt/keyrings/ratrix.gpg",
        "dnf config-manager addrepo --from-repofile=",
        "index.html",
        "-type l",
        "base64 --decode",
        "GPG key diagnostics",
    ):
        if tok not in pages_text:
            raise ValidationError(f"publish_pages_repo.sh missing '{tok}'")
    if "autorefresh" in pages_text:
        raise ValidationError("publish_pages_repo.sh / ratrix.repo must not contain DNF4-only 'autorefresh'")
    if "apt-key" in pages_text or "ratrix.list" in pages_text:
        raise ValidationError("publish_pages_repo.sh must use DEB822 ratrix.sources, not legacy apt-key or ratrix.list")


def check_workflow_no_secrets_in_if(path: pathlib.Path, text: str) -> None:
    """Fail if any `if:` expression in a GitHub Actions workflow references `secrets.`."""
    for lineno, line in enumerate(text.splitlines(), 1):
        if re.match(r"^\s*(?:-\s+)?if\s*:", line) and re.search(r"\bsecrets\.", line):
            raise ValidationError(
                f"Invalid GitHub Actions `if:` referencing `secrets.` in {path}:{lineno}"
            )


def validate_workflows_and_no_snap(root: pathlib.Path) -> None:
    workflow_files = sorted((root / ".github/workflows").glob("*.yml"))
    if not workflow_files:
        raise ValidationError("No workflow files found under .github/workflows/")
    for wf in workflow_files:
        wf_text = validate_yaml_syntax(wf)
        check_workflow_no_secrets_in_if(wf, wf_text)

    release_yml = root / ".github/workflows/release.yml"
    ci_yml = root / ".github/workflows/ci.yml"
    rel_text = validate_yaml_syntax(release_yml)
    validate_yaml_syntax(ci_yml)

    for tok in (
        "build_deb.sh",
        "build_rpm.sh",
        "publish-pages-repo",
        "REPO_GPG_PRIVATE_KEY",
        "actions/configure-pages@v5",
        "actions/upload-pages-artifact@v4",
        "actions/deploy-pages@v4",
        "publish-aur",
        "AUR_SSH_PRIVATE_KEY",
    ):
        if tok not in rel_text:
            raise ValidationError(f"release.yml missing '{tok}'")

    if "peaceiris/actions-gh-pages" in rel_text:
        raise ValidationError("release.yml must not reference peaceiris/actions-gh-pages")

    snap_hits = list(root.glob("**/snapcraft.yaml")) + list(root.glob("packaging/snap*"))
    if snap_hits:
        raise ValidationError(f"Forbidden Snapcraft artifacts found: {snap_hits}")


def validate_repo(root: pathlib.Path) -> None:
    validate_flake(root)
    validate_aur(root)
    validate_flatpak(root)
    validate_linux_repos(root)
    validate_workflows_and_no_snap(root)


def run_self_test() -> None:
    # 1. Positive test against live repo
    validate_repo(REPO_ROOT)

    # 2. Negative tests in isolated temp dir
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = pathlib.Path(tmp)
        bad_nix = "{ a = [ 1 2 ; }"
        try:
            check_balanced_nix(bad_nix)
            raise AssertionError("Expected ValidationError for unbalanced Nix")
        except ValidationError:
            pass

        tab_yaml = tmp_path / "bad.yml"
        tab_yaml.write_text("key:\n\t- val\n", encoding="utf-8")
        try:
            validate_yaml_syntax(tab_yaml)
            raise AssertionError("Expected ValidationError for tab in YAML")
        except ValidationError:
            pass

        bad_sh = tmp_path / "bad.sh"
        bad_sh.write_text("#!/usr/bin/env bash\nif true; then\n", encoding="utf-8")
        try:
            validate_bash_script(bad_sh)
            raise AssertionError("Expected ValidationError for invalid bash syntax")
        except ValidationError:
            pass

        bad_wf = tmp_path / "bad_workflow.yml"
        bad_wf_text = "jobs:\n  deploy:\n    if: ${{ secrets.DEPLOY_KEY != '' }}\n    runs-on: ubuntu-latest\n"
        bad_wf.write_text(bad_wf_text, encoding="utf-8")
        try:
            check_workflow_no_secrets_in_if(bad_wf, bad_wf_text)
            raise AssertionError("Expected ValidationError for `if:` referencing `secrets.`")
        except ValidationError:
            pass

        manifest_ok = (REPO_ROOT / f"packaging/flatpak/{FLATPAK_APP_ID}.yml").read_text(encoding="utf-8")
        try:
            validate_flatpak_manifest_text(manifest_ok.replace("runtime-version: '26.08'", "runtime-version: '24.08'"))
            raise AssertionError("Expected ValidationError for EOL Flatpak runtime 24.08")
        except ValidationError:
            pass

        try:
            validate_flatpak_manifest_text(
                manifest_ok.replace(
                    "- --talk-name=org.freedesktop.Notifications",
                    "- --talk-name=org.freedesktop.Notifications\n  - --talk-name=org.freedesktop.portal.Desktop",
                )
            )
            raise AssertionError("Expected ValidationError for forbidden org.freedesktop.portal.Desktop talk-name")
        except ValidationError:
            pass

        partial_icon_xml = (
            '<components version="1.2" media_baseurl="https://dl.flathub.org/media/">'
            '<component type="desktop-application">'
            '<icon type="remote">io/github/m_k_b_solutions.Ratrix/hash/icons/128x128/icon.png</icon>'
            '<screenshots><screenshot>'
            '<image type="source">https://dl.flathub.org/media/io/github/m_k_b_solutions.Ratrix/hash/screenshots/image-1_orig.png</image>'
            '</screenshot></screenshots></component></components>'
        )
        try:
            validate_flatpak_compose_xml(partial_icon_xml)
            raise AssertionError("Expected ValidationError for partial remote icon URL")
        except ValidationError:
            pass

        partial_screenshot_xml = (
            '<components version="1.2" media_baseurl="https://dl.flathub.org/media/">'
            '<component type="desktop-application">'
            '<icon type="remote">https://dl.flathub.org/media/io/github/m_k_b_solutions.Ratrix/hash/icons/128x128/icon.png</icon>'
            '<screenshots><screenshot>'
            '<image type="source">io/github/m_k_b_solutions.Ratrix/hash/screenshots/image-1_orig.png</image>'
            '</screenshot></screenshots></component></components>'
        )
        try:
            validate_flatpak_compose_xml(partial_screenshot_xml)
            raise AssertionError("Expected ValidationError for partial screenshot URL")
        except ValidationError:
            pass

        full_urls_xml = (
            '<components version="1.2">'
            '<component type="desktop-application">'
            '<icon type="remote">https://dl.flathub.org/media/io/github/m_k_b_solutions.Ratrix/hash/icons/128x128/icon.png</icon>'
            '<screenshots><screenshot>'
            '<image type="source">https://dl.flathub.org/media/io/github/m_k_b_solutions.Ratrix/hash/screenshots/image-1_orig.png</image>'
            '</screenshot></screenshots></component></components>'
        )
        validate_flatpak_compose_xml(full_urls_xml)

    if shutil.which("gpg") and shutil.which("base64"):
        _self_test_pages_gpg_signing(REPO_ROOT / "packaging/linux-repos/publish_pages_repo.sh")

    print("validate_packaging.py --self-test: ALL PASSED (11/11)")


def _self_test_pages_gpg_signing(script_path: pathlib.Path) -> None:
    """Verify publish_pages_repo.sh handles raw armored, CRLF, base64, and invalid GPG keys with zero leaks."""
    with tempfile.TemporaryDirectory() as ghome:
        os.chmod(ghome, 0o700)
        genv = os.environ.copy()
        genv["GNUPGHOME"] = ghome
        batch = (
            "%no-protection\n"
            "Key-Type: eddsa\n"
            "Key-Curve: ed25519\n"
            "Key-Usage: sign\n"
            "Name-Real: Ratrix Self-Test\n"
            "Name-Email: selftest@example.invalid\n"
            "Expire-Date: 1d\n"
            "%commit\n"
        )
        subprocess.run(["gpg", "--batch", "--gen-key"], input=batch.encode(), env=genv, check=True, capture_output=True)
        armored_sec = subprocess.check_output(["gpg", "--batch", "--armor", "--export-secret-keys"], env=genv)
        binary_sec = subprocess.check_output(["gpg", "--batch", "--export-secret-keys"], env=genv)
        subprocess.run(["gpgconf", "--kill", "gpg-agent"], env=genv, capture_output=True)

    def run_case(key_env: str, expect_ok: bool) -> subprocess.CompletedProcess[str]:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            mock_bin = tmp_path / "bin"
            mock_bin.mkdir()
            for name, body in (
                ("dpkg-scanpackages", "#!/usr/bin/env bash\necho 'Package: ratrix'\n"),
                ("apt-ftparchive", "#!/usr/bin/env bash\necho 'Origin: Ratrix'\n"),
                ("createrepo_c", "#!/usr/bin/env bash\nmkdir -p \"$1/repodata\"\necho '<repomd/>' > \"$1/repodata/repomd.xml\"\n"),
            ):
                p = mock_bin / name
                p.write_text(body, encoding="utf-8")
                p.chmod(0o755)
            dist_dir = tmp_path / "dist"
            pages_dir = tmp_path / "pages"
            dist_dir.mkdir()
            (dist_dir / "ratrix_0.3.2_amd64.deb").write_bytes(b"deb")
            (dist_dir / "ratrix-0.3.2-1.x86_64.rpm").write_bytes(b"rpm")

            env = os.environ.copy()
            env["PATH"] = f"{mock_bin}:{env.get('PATH', '')}"
            env["REPO_GPG_PRIVATE_KEY"] = key_env
            env.pop("REPO_GPG_PASSPHRASE", None)
            res = subprocess.run(["bash", str(script_path), str(dist_dir), str(pages_dir)], env=env, capture_output=True, text=True)
            if expect_ok:
                if res.returncode != 0:
                    raise ValidationError(f"publish_pages_repo.sh GPG self-test failed: {res.stderr}")
                pub = pages_dir / "apt/public.gpg"
                if not pub.is_file() or (stat.S_IMODE(pub.stat().st_mode) & 0o444) != 0o444:
                    raise ValidationError("Generated public.gpg missing or not world-readable")
                with tempfile.TemporaryDirectory() as vhome:
                    os.chmod(vhome, 0o700)
                    venv = os.environ.copy()
                    venv["GNUPGHOME"] = vhome
                    subprocess.run(["gpg", "--batch", "--import", str(pub)], env=venv, check=True, capture_output=True)
                    subprocess.run(["gpg", "--batch", "--verify", str(pages_dir / "apt/dists/stable/Release.gpg"), str(pages_dir / "apt/dists/stable/Release")], env=venv, check=True, capture_output=True)
                    subprocess.run(["gpg", "--batch", "--verify", str(pages_dir / "apt/dists/stable/InRelease")], env=venv, check=True, capture_output=True)
                    subprocess.run(["gpg", "--batch", "--verify", str(pages_dir / "rpm/repodata/repomd.xml.asc"), str(pages_dir / "rpm/repodata/repomd.xml")], env=venv, check=True, capture_output=True)
                    subprocess.run(["gpgconf", "--kill", "gpg-agent"], env=venv, capture_output=True)
            else:
                if res.returncode == 0:
                    raise ValidationError("Expected publish_pages_repo.sh to fail on invalid GPG key")
            return res

    # Raw LF armored, CRLF armored, single-line base64 armored, single-line base64 binary
    run_case(armored_sec.decode(), True)
    run_case(armored_sec.decode().replace("\n", "\r\n"), True)
    run_case(base64.b64encode(armored_sec).decode(), True)
    run_case(base64.b64encode(binary_sec).decode(), True)

    sentinel = "INVALID_KEY_SENTINEL_MUST_NOT_LEAK_42"
    bad_res = run_case(sentinel, False)
    if sentinel in (bad_res.stdout + bad_res.stderr):
        raise ValidationError("publish_pages_repo.sh leaked raw secret content in diagnostics")
    if "GPG key diagnostics" not in bad_res.stderr:
        raise ValidationError("publish_pages_repo.sh missing zero-leak diagnostics on failure")


def main() -> int:
    parser = argparse.ArgumentParser(description="Validate Ratrix Linux packaging assets.")
    parser.add_argument("--self-test", action="store_true", help="Run deterministic self-tests.")
    args = parser.parse_args()

    try:
        if args.self_test:
            run_self_test()
        else:
            validate_repo(REPO_ROOT)
            print("validate_packaging.py: ALL PACKAGING CHECKS PASSED (5/5 suites)")
    except ValidationError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
