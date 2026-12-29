#!/usr/bin/env python3
"""Deterministic validator for Ratrix GitHub-hosted Linux packaging."""

from __future__ import annotations

import argparse
import base64
import hashlib
import json
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys
import tarfile
import tempfile


REPO_ROOT = pathlib.Path(__file__).resolve().parent.parent


class ValidationError(Exception):
    """Raised when a packaging check fails."""


def validate_bash_script(path: pathlib.Path) -> None:
    if not path.is_file():
        raise ValidationError(f"Missing script: {path}")
    res = subprocess.run(["bash", "-n", str(path)], capture_output=True, text=True)
    if res.returncode != 0:
        raise ValidationError(f"bash -n failed for {path}: {res.stderr.strip()}")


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
        "actions/configure-pages@v6",
        "actions/upload-pages-artifact@v4",
        "actions/deploy-pages@v5",
    ):
        if tok not in rel_text:
            raise ValidationError(f"release.yml missing '{tok}'")

    if "peaceiris/actions-gh-pages" in rel_text:
        raise ValidationError("release.yml must not reference peaceiris/actions-gh-pages")

    snap_hits = list(root.glob("**/snapcraft.yaml")) + list(root.glob("packaging/snap*"))
    if snap_hits:
        raise ValidationError(f"Forbidden Snapcraft artifacts found: {snap_hits}")


def validate_install_script(root: pathlib.Path) -> None:
    script = root / "assets/linux/install.sh"
    validate_bash_script(script)
    text = script.read_text(encoding="utf-8")
    for tok in (
        "set -euo pipefail",
        "${BASH_SOURCE[0]:-}",
        "api.github.com/repos/${REPO_SLUG}/releases",
        "${RELEASE_API_BASE}/latest",
        "${RELEASE_API_BASE}/tags/${REQUESTED_VERSION}",
        "SHA256SUMS.txt",
        "ratrix-${tag}-${arch}-linux.tar.gz",
        ".ratrix.new.$$",
        "mv -f",
        "mktemp -d",
        "trap cleanup EXIT",
        "--skip-checksum",
        "RATRIX_RELEASE_ARCHIVE_URL",
        "RATRIX_RELEASE_API_URL",
    ):
        if tok not in text:
            raise ValidationError(f"install.sh missing '{tok}'")
    rel = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
    if 'STAGE_DIR="ratrix-${GITHUB_REF_NAME}-x86_64-linux"' not in rel or "SHA256SUMS.txt" not in rel:
        raise ValidationError("release.yml archive/checksum naming no longer matches install.sh")


def validate_windows_installer(root: pathlib.Path) -> None:
    iss_path = root / "assets/windows/ratrix.iss"
    if not iss_path.is_file():
        raise ValidationError(f"Missing Windows Inno Setup script: {iss_path}")
    iss_text = iss_path.read_text(encoding="utf-8")
    for tok in (
        "AppId=io.github.m_k_b_solutions.Ratrix",
        "PrivilegesRequired=lowest",
        "PrivilegesRequiredOverridesAllowed=dialog",
        r"DefaultDirName={autopf}\Ratrix",
        "CloseApplications=yes",
        "ArchitecturesAllowed=x64compatible",
        "ArchitecturesInstallIn64BitMode=x64compatible",
        'AppUserModelID: "io.github.m_k_b_solutions.Ratrix"',
        r"Software\Classes\AppUserModelId\io.github.m_k_b_solutions.Ratrix",
        r"Software\Microsoft\Windows\CurrentVersion\Run",
        "OutputBaseFilename=ratrix-{#RatrixTag}-x86_64-windows-setup",
        "skipifsilent",
        "/RATRIX_RELAUNCH",
        "ShouldRelaunchAfterSilentUpdate",
        "runasoriginaluser",
    ):
        if tok not in iss_text:
            raise ValidationError(f"assets/windows/ratrix.iss missing '{tok}'")

    desktop_mod = root / "crates/ratrix/src/desktop/mod.rs"
    desktop_win = root / "crates/ratrix/src/desktop/windows.rs"
    if not desktop_mod.is_file() or not desktop_win.is_file():
        raise ValidationError("Missing desktop/mod.rs or desktop/windows.rs")
    mod_text = desktop_mod.read_text(encoding="utf-8")
    win_text = desktop_win.read_text(encoding="utf-8")
    if 'pub const WINDOWS_APP_USER_MODEL_ID: &str = "io.github.m_k_b_solutions.Ratrix";' not in mod_text:
        raise ValidationError('desktop/mod.rs must define WINDOWS_APP_USER_MODEL_ID = "io.github.m_k_b_solutions.Ratrix"')
    if "resolve_windows_notification_app_id" not in win_text or ".app_id(" not in win_text:
        raise ValidationError("desktop/windows.rs must call .app_id(...) using resolve_windows_notification_app_id")

    rel_path = root / ".github/workflows/release.yml"
    rel_text = rel_path.read_text(encoding="utf-8")
    if r"assets\windows\ratrix.iss" not in rel_text and "assets/windows/ratrix.iss" not in rel_text:
        raise ValidationError("release.yml must invoke assets/windows/ratrix.iss")
    if "ratrix-windows-installer" not in rel_text:
        raise ValidationError("release.yml missing ratrix-windows-installer artifact")
    if rel_text.count("ratrix-*-x86_64-windows-setup.exe") < 4:
        raise ValidationError(
            "release.yml must include ratrix-*-x86_64-windows-setup.exe in upload, SHA256SUMS.txt, bundle, and release"
        )


def validate_winget_and_signing_docs(root: pathlib.Path) -> None:
    winget_gen = root / "packaging/winget/generate_manifests.py"
    if not winget_gen.is_file():
        raise ValidationError(f"Missing WinGet manifest generator: {winget_gen}")
    compile_res = subprocess.run(
        [sys.executable, "-m", "py_compile", str(winget_gen)],
        capture_output=True,
        text=True,
    )
    if compile_res.returncode != 0:
        raise ValidationError(
            f"py_compile failed for {winget_gen}: {compile_res.stderr.strip()}"
        )
    gen_text = winget_gen.read_text(encoding="utf-8")
    for tok in (
        "M-K-B-Solutions.Ratrix",
        "io.github.m_k_b_solutions.Ratrix_is1",
        "ratrix-v{ver}-x86_64-windows-setup.exe",
        "/CURRENTUSER",
        "/ALLUSERS",
    ):
        if tok not in gen_text:
            raise ValidationError(f"generate_manifests.py missing '{tok}'")

    signing_policy = root / "CODE_SIGNING_POLICY.md"
    if not signing_policy.is_file():
        raise ValidationError(f"Missing code signing policy: {signing_policy}")
    signing_text = signing_policy.read_text(encoding="utf-8")
    for tok in ("SignPath", "Approvers", "Committers", "HSM", "MFA", "PRIVACY.md", "ratrix.exe"):
        if tok not in signing_text:
            raise ValidationError(f"CODE_SIGNING_POLICY.md missing '{tok}'")

    privacy_doc = root / "PRIVACY.md"
    if not privacy_doc.is_file():
        raise ValidationError(f"Missing privacy policy: {privacy_doc}")
    privacy_text = privacy_doc.read_text(encoding="utf-8")
    for tok in (
        "telemetry",
        "api.github.com/repos/M-K-B-Solutions/Ratrix/releases/latest",
        "auto_check_updates",
        "Settings -> General",
    ):
        if tok not in privacy_text:
            raise ValidationError(f"PRIVACY.md missing '{tok}'")

    rel_path = root / ".github/workflows/release.yml"
    rel_text = rel_path.read_text(encoding="utf-8")
    for tok in (
        "publish-winget",
        "vedantmgoyal9/winget-releaser@v2",
        "M-K-B-Solutions.Ratrix",
        "env.WINGET_TOKEN != ''",
    ):
        if tok not in rel_text:
            raise ValidationError(f"release.yml missing '{tok}'")


def validate_release_signing(root: pathlib.Path) -> None:
    sign_script = root / "packaging/signing/sign_checksums.py"
    if not sign_script.is_file():
        raise ValidationError(f"Missing Ed25519 signing script: {sign_script}")
    compile_res = subprocess.run(
        [sys.executable, "-m", "py_compile", str(sign_script)],
        capture_output=True,
        text=True,
    )
    if compile_res.returncode != 0:
        raise ValidationError(
            f"py_compile failed for {sign_script}: {compile_res.stderr.strip()}"
        )
    sign_text = sign_script.read_text(encoding="utf-8")
    for tok in ("# ratrix-ed25519-v1", "RELEASE_ED25519_PRIVATE_KEY", "-rawin", "--self-test"):
        if tok not in sign_text:
            raise ValidationError(f"sign_checksums.py missing '{tok}'")

    verify_rs = root / "crates/ratrix/src/update_verify.rs"
    if not verify_rs.is_file():
        raise ValidationError(f"Missing Rust update verifier: {verify_rs}")
    verify_text = verify_rs.read_text(encoding="utf-8")
    for tok in (
        "verify_strict",
        "SigningKeyNotConfigured",
        "TRUSTED_RELEASE_HOSTS",
        "RATRIX_RELEASE_PUBLIC_KEY_B64",
    ):
        if tok not in verify_text:
            raise ValidationError(f"update_verify.rs missing '{tok}'")

    rel_text = (root / ".github/workflows/release.yml").read_text(encoding="utf-8")
    for tok in (
        "RELEASE_ED25519_PRIVATE_KEY",
        "RATRIX_RELEASE_PUBLIC_KEY_B64",
        "SHA256SUMS.txt.sig",
        "packaging/signing/sign_checksums.py",
    ):
        if tok not in rel_text:
            raise ValidationError(f"release.yml missing '{tok}'")


def validate_whats_new_manifest(root: pathlib.Path) -> None:
    manifest_path = root / "assets/whats_new.json"
    if not manifest_path.is_file():
        raise ValidationError(f"Missing release notes manifest: {manifest_path}")
    cargo_toml = root / "Cargo.toml"
    if not cargo_toml.is_file():
        raise ValidationError(f"Missing Cargo.toml: {cargo_toml}")

    cargo_text = cargo_toml.read_text(encoding="utf-8")
    in_ws_pkg = False
    workspace_version: str | None = None
    for line in cargo_text.splitlines():
        stripped = line.strip()
        if stripped.startswith("[") and stripped.endswith("]"):
            in_ws_pkg = stripped == "[workspace.package]"
            continue
        if in_ws_pkg:
            m = re.match(r'^version\s*=\s*"([^"]+)"$', stripped)
            if m:
                workspace_version = m.group(1).strip()
                break
    if not workspace_version:
        raise ValidationError(f"Could not read [workspace.package].version from {cargo_toml}")

    try:
        entries = json.loads(manifest_path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as exc:
        raise ValidationError(f"Invalid JSON in {manifest_path}: {exc}") from exc

    if not isinstance(entries, list) or not entries:
        raise ValidationError(f"{manifest_path} must be a non-empty JSON array")

    def _norm(ver: str) -> str:
        return ver.strip().lstrip("vV")

    matching = [
        entry
        for entry in entries
        if isinstance(entry, dict)
        and isinstance(entry.get("version"), str)
        and _norm(entry["version"]) == _norm(workspace_version)
    ]
    if not matching:
        raise ValidationError(
            f"{manifest_path} missing entry for Cargo.toml workspace.package.version '{workspace_version}'"
        )

    entry = matching[0]
    bullets: list[str] = []
    for key in ("all", "linux", "windows"):
        vals = entry.get(key, [])
        if not isinstance(vals, list) or not all(isinstance(v, str) for v in vals):
            raise ValidationError(f"{manifest_path} entry '{workspace_version}' field '{key}' must be a list of strings")
        bullets.extend(v.strip() for v in vals if v.strip())
    if not bullets:
        raise ValidationError(
            f"{manifest_path} entry '{workspace_version}' must contain at least one non-empty bullet across all/linux/windows"
        )


def validate_repo(root: pathlib.Path) -> int:
    suites = (
        validate_install_script,
        validate_linux_repos,
        validate_workflows_and_no_snap,
        validate_windows_installer,
        validate_winget_and_signing_docs,
        validate_release_signing,
        validate_whats_new_manifest,
    )
    for check in suites:
        check(root)
    return len(suites)


def run_self_test() -> None:
    passed = 0

    # 1. Positive test against live repo
    validate_repo(REPO_ROOT)
    passed += 1

    # 2. Negative tests in isolated temp dir
    with tempfile.TemporaryDirectory() as tmp:
        tmp_path = pathlib.Path(tmp)

        tab_yaml = tmp_path / "bad.yml"
        tab_yaml.write_text("key:\n\t- val\n", encoding="utf-8")
        try:
            validate_yaml_syntax(tab_yaml)
            raise AssertionError("Expected ValidationError for tab in YAML")
        except ValidationError:
            passed += 1

        bad_sh = tmp_path / "bad.sh"
        bad_sh.write_text("#!/usr/bin/env bash\nif true; then\n", encoding="utf-8")
        try:
            validate_bash_script(bad_sh)
            raise AssertionError("Expected ValidationError for invalid bash syntax")
        except ValidationError:
            passed += 1

        bad_wf = tmp_path / "bad_workflow.yml"
        bad_wf_text = "jobs:\n  deploy:\n    if: ${{ secrets.DEPLOY_KEY != '' }}\n    runs-on: ubuntu-latest\n"
        bad_wf.write_text(bad_wf_text, encoding="utf-8")
        try:
            check_workflow_no_secrets_in_if(bad_wf, bad_wf_text)
            raise AssertionError("Expected ValidationError for `if:` referencing `secrets.`")
        except ValidationError:
            passed += 1

        def _make_win_fixture(iss_override: str | None = None, mod_override: str | None = None) -> pathlib.Path:
            fx = tmp_path / f"win_fx_{passed}"
            (fx / "assets/windows").mkdir(parents=True, exist_ok=True)
            (fx / "crates/ratrix/src/desktop").mkdir(parents=True, exist_ok=True)
            (fx / ".github/workflows").mkdir(parents=True, exist_ok=True)
            iss_src = (REPO_ROOT / "assets/windows/ratrix.iss").read_text(encoding="utf-8")
            mod_src = (REPO_ROOT / "crates/ratrix/src/desktop/mod.rs").read_text(encoding="utf-8")
            win_src = (REPO_ROOT / "crates/ratrix/src/desktop/windows.rs").read_text(encoding="utf-8")
            rel_src = (REPO_ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
            (fx / "assets/windows/ratrix.iss").write_text(
                iss_src if iss_override is None else iss_override, encoding="utf-8"
            )
            (fx / "crates/ratrix/src/desktop/mod.rs").write_text(
                mod_src if mod_override is None else mod_override, encoding="utf-8"
            )
            (fx / "crates/ratrix/src/desktop/windows.rs").write_text(win_src, encoding="utf-8")
            (fx / ".github/workflows/release.yml").write_text(rel_src, encoding="utf-8")
            return fx

        bad_priv_iss = (REPO_ROOT / "assets/windows/ratrix.iss").read_text(encoding="utf-8").replace(
            "PrivilegesRequired=lowest", "PrivilegesRequired=admin"
        )
        try:
            validate_windows_installer(_make_win_fixture(iss_override=bad_priv_iss))
            raise AssertionError("Expected ValidationError for missing PrivilegesRequired=lowest")
        except ValidationError:
            passed += 1

        bad_aumid_mod = (REPO_ROOT / "crates/ratrix/src/desktop/mod.rs").read_text(encoding="utf-8").replace(
            '"io.github.m_k_b_solutions.Ratrix"', '"org.wrong.App"'
        )
        try:
            validate_windows_installer(_make_win_fixture(mod_override=bad_aumid_mod))
            raise AssertionError("Expected ValidationError for mismatched Windows AppUserModelID")
        except ValidationError:
            passed += 1

        def _make_winget_fixture(
            signing_override: str | None = None, privacy_override: str | None = None
        ) -> pathlib.Path:
            fx = tmp_path / f"winget_fx_{passed}"
            (fx / "packaging/winget").mkdir(parents=True, exist_ok=True)
            (fx / ".github/workflows").mkdir(parents=True, exist_ok=True)
            gen_src = (REPO_ROOT / "packaging/winget/generate_manifests.py").read_text(encoding="utf-8")
            sig_src = (REPO_ROOT / "CODE_SIGNING_POLICY.md").read_text(encoding="utf-8")
            prv_src = (REPO_ROOT / "PRIVACY.md").read_text(encoding="utf-8")
            rel_src = (REPO_ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")
            (fx / "packaging/winget/generate_manifests.py").write_text(gen_src, encoding="utf-8")
            (fx / "CODE_SIGNING_POLICY.md").write_text(
                sig_src if signing_override is None else signing_override, encoding="utf-8"
            )
            (fx / "PRIVACY.md").write_text(
                prv_src if privacy_override is None else privacy_override, encoding="utf-8"
            )
            (fx / ".github/workflows/release.yml").write_text(rel_src, encoding="utf-8")
            return fx

        bad_privacy = (REPO_ROOT / "PRIVACY.md").read_text(encoding="utf-8").replace(
            "auto_check_updates", "removed_flag"
        )
        try:
            validate_winget_and_signing_docs(_make_winget_fixture(privacy_override=bad_privacy))
            raise AssertionError("Expected ValidationError for missing auto_check_updates disclosure")
        except ValidationError:
            passed += 1

        bad_signing = (REPO_ROOT / "CODE_SIGNING_POLICY.md").read_text(encoding="utf-8").replace(
            "Approvers", "Signers"
        )
        try:
            validate_winget_and_signing_docs(_make_winget_fixture(signing_override=bad_signing))
            raise AssertionError("Expected ValidationError for missing Approvers section")
        except ValidationError:
            passed += 1

        def _make_whats_new_fixture(cargo_ver: str, manifest_content: str) -> pathlib.Path:
            fx = tmp_path / f"whats_new_fx_{passed}"
            (fx / "assets").mkdir(parents=True, exist_ok=True)
            (fx / "Cargo.toml").write_text(
                f'[workspace.package]\nversion = "{cargo_ver}"\n',
                encoding="utf-8",
            )
            (fx / "assets/whats_new.json").write_text(manifest_content, encoding="utf-8")
            return fx

        # Valid manifest passes
        validate_whats_new_manifest(
            _make_whats_new_fixture(
                "0.4.16",
                json.dumps([{"version": "0.4.16", "headline": "Fix", "all": ["Fixed audio."]}]),
            )
        )
        passed += 1

        # Invalid JSON fails
        try:
            validate_whats_new_manifest(_make_whats_new_fixture("0.4.16", "{bad json"))
            raise AssertionError("Expected ValidationError for invalid whats_new.json")
        except ValidationError:
            passed += 1

        # Missing matching version fails
        try:
            validate_whats_new_manifest(
                _make_whats_new_fixture(
                    "0.4.17",
                    json.dumps([{"version": "0.4.16", "headline": "Fix", "all": ["Fixed audio."]}]),
                )
            )
            raise AssertionError("Expected ValidationError for missing version in whats_new.json")
        except ValidationError:
            passed += 1

        # Empty bullets across all/linux/windows fails
        try:
            validate_whats_new_manifest(
                _make_whats_new_fixture(
                    "0.4.16",
                    json.dumps(
                        [{"version": "0.4.16", "headline": "Empty", "all": [], "linux": ["  "], "windows": []}]
                    ),
                )
            )
            raise AssertionError("Expected ValidationError for empty bullets in whats_new.json")
        except ValidationError:
            passed += 1

    winget_selftest = subprocess.run(
        [sys.executable, str(REPO_ROOT / "packaging/winget/generate_manifests.py"), "--self-test"],
        capture_output=True,
        text=True,
    )
    if winget_selftest.returncode != 0:
        raise ValidationError(
            f"generate_manifests.py --self-test failed: {winget_selftest.stderr.strip()}"
        )
    passed += 1

    sign_selftest = subprocess.run(
        [sys.executable, str(REPO_ROOT / "packaging/signing/sign_checksums.py"), "--self-test"],
        capture_output=True,
        text=True,
    )
    if sign_selftest.returncode != 0:
        raise ValidationError(
            f"sign_checksums.py --self-test failed: {sign_selftest.stderr.strip()}"
        )
    passed += 1

    with tempfile.TemporaryDirectory() as tmp_sig:
        fx = pathlib.Path(tmp_sig)
        (fx / "packaging/signing").mkdir(parents=True, exist_ok=True)
        (fx / "crates/ratrix/src").mkdir(parents=True, exist_ok=True)
        (fx / ".github/workflows").mkdir(parents=True, exist_ok=True)
        (fx / "packaging/signing/sign_checksums.py").write_text(
            (REPO_ROOT / "packaging/signing/sign_checksums.py").read_text(encoding="utf-8"),
            encoding="utf-8",
        )
        (fx / "crates/ratrix/src/update_verify.rs").write_text(
            (REPO_ROOT / "crates/ratrix/src/update_verify.rs")
            .read_text(encoding="utf-8")
            .replace("verify_strict", "verify_unchecked"),
            encoding="utf-8",
        )
        (fx / ".github/workflows/release.yml").write_text(
            (REPO_ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8"),
            encoding="utf-8",
        )
        try:
            validate_release_signing(fx)
            raise AssertionError("Expected ValidationError for missing verify_strict")
        except ValidationError:
            passed += 1

    if all(shutil.which(t) for t in ("bash", "tar", "sha256sum", "curl", "install")):
        passed += _self_test_install_script_stdin_remote(REPO_ROOT)

    if shutil.which("gpg") and shutil.which("base64"):
        _self_test_pages_gpg_signing(REPO_ROOT / "packaging/linux-repos/publish_pages_repo.sh")
        passed += 1

    print(f"validate_packaging.py --self-test: ALL PASSED ({passed}/{passed})")


def _build_mock_release(rel_dir: pathlib.Path, tag: str, version_text: str) -> pathlib.Path:
    """Create ratrix-<tag>-x86_64-linux.tar.gz + SHA256SUMS.txt + release.json (file:// URLs)."""
    rel_dir.mkdir(parents=True, exist_ok=True)
    stage = rel_dir / "stage"
    top = stage / f"ratrix-{tag}-x86_64-linux"
    (top / "assets/linux").mkdir(parents=True)
    (top / "assets/icons").mkdir(parents=True)
    binary = top / "ratrix"
    binary.write_text(f"#!/usr/bin/env bash\necho 'ratrix {version_text}'\n", encoding="utf-8")
    binary.chmod(0o755)
    shutil.copy(REPO_ROOT / "assets/linux/dev.ratrix.Ratrix.desktop", top / "assets/linux/")
    shutil.copy(REPO_ROOT / "assets/linux/install.sh", top / "assets/linux/install.sh")
    shutil.copy(REPO_ROOT / "assets/icons/ratrix.svg", top / "assets/icons/")
    for size in (16, 24, 32, 48, 64, 128, 256, 512):
        shutil.copy(REPO_ROOT / f"assets/icons/ratrix-{size}.png", top / "assets/icons/")
    archive = rel_dir / f"ratrix-{tag}-x86_64-linux.tar.gz"
    with tarfile.open(archive, "w:gz") as tf:
        tf.add(top, arcname=top.name)
    shutil.rmtree(stage)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    (rel_dir / "SHA256SUMS.txt").write_text(f"{digest}  {archive.name}\n", encoding="utf-8")
    api = (
        '{"tag_name": "%s", "assets": [\n'
        '  {"name": "%s", "browser_download_url": "%s"},\n'
        '  {"name": "SHA256SUMS.txt", "browser_download_url": "%s"}\n]}\n'
    ) % (tag, archive.name, archive.as_uri(), (rel_dir / "SHA256SUMS.txt").as_uri())
    (rel_dir / "release.json").write_text(api, encoding="utf-8")
    return archive


def _self_test_install_script_stdin_remote(root: pathlib.Path) -> int:
    """Simulate `curl ... | bash` (script on stdin, empty cwd) against a mock release."""
    script = (root / "assets/linux/install.sh").read_bytes()
    passed = 0

    def run(tmp: pathlib.Path, home: pathlib.Path, extra_env: dict, args: list[str] | None = None,
            path_prefix: pathlib.Path | None = None) -> subprocess.CompletedProcess:
        cwd = tmp / "empty-cwd"
        cwd.mkdir(exist_ok=True)
        env = {k: v for k, v in os.environ.items() if not k.startswith(("RATRIX_", "XDG_"))}
        env["HOME"] = str(home)
        env["TMPDIR"] = str(tmp / "tmpdir")
        (tmp / "tmpdir").mkdir(exist_ok=True)
        if path_prefix:
            env["PATH"] = f"{path_prefix}:{env['PATH']}"
        env.update(extra_env)
        return subprocess.run(["bash", "-s", "--", *(args or [])], input=script, cwd=cwd, env=env,
                              capture_output=True)

    def check_installed(home: pathlib.Path, version_text: str) -> None:
        binp = home / ".local/bin/ratrix"
        if not binp.is_file() or not os.access(binp, os.X_OK):
            raise ValidationError("stdin install: ratrix binary not installed/executable")
        if f"ratrix {version_text}" not in subprocess.check_output([str(binp), "--version"], text=True):
            raise ValidationError(f"stdin install: expected installed version {version_text}")
        data = home / ".local/share"
        desktop = data / "applications/dev.ratrix.Ratrix.desktop"
        if not desktop.is_file() or f"Exec={binp}" not in desktop.read_text(encoding="utf-8"):
            raise ValidationError("stdin install: desktop entry missing or Exec= not rewritten")
        if not (data / "icons/hicolor/scalable/apps/ratrix.svg").is_file():
            raise ValidationError("stdin install: svg icon missing")
        for size in (16, 24, 32, 48, 64, 128, 256, 512):
            if not (data / f"icons/hicolor/{size}x{size}/apps/ratrix.png").is_file():
                raise ValidationError(f"stdin install: {size}px icon missing")
        if list((home / ".local/bin").glob(".ratrix.new.*")):
            raise ValidationError("stdin install: leftover .ratrix.new.* temp file")

    with tempfile.TemporaryDirectory() as t:
        tmp = pathlib.Path(t)
        rel = tmp / "rel"
        archive = _build_mock_release(rel, "v9.9.9", "9.9.9")
        home = tmp / "home"
        home.mkdir()

        # 1. Valid archive via archive-URL override; no local binary available.
        res = run(tmp, home, {"RATRIX_RELEASE_ARCHIVE_URL": archive.as_uri()})
        if res.returncode != 0:
            raise ValidationError(f"stdin install (archive URL) failed: {res.stderr.decode()}")
        if b"SHA-256 verified" not in res.stdout:
            raise ValidationError("stdin install did not report checksum verification")
        check_installed(home, "9.9.9")
        passed += 1

        # 2. Release-API path (RATRIX_RELEASE_API_URL) + atomic update over an existing binary.
        inode_before = (home / ".local/bin/ratrix").stat().st_ino
        _build_mock_release(tmp / "rel2", "v9.9.10", "9.9.10")
        res = run(tmp, home, {"RATRIX_RELEASE_API_URL": (tmp / "rel2/release.json").as_uri()}, ["--remote"])
        if res.returncode != 0:
            raise ValidationError(f"stdin update (API URL) failed: {res.stderr.decode()}")
        check_installed(home, "9.9.10")
        if (home / ".local/bin/ratrix").stat().st_ino == inode_before:
            raise ValidationError("update did not atomically replace the binary (same inode)")
        passed += 1

        # 3. Updating while the old binary is executing must not hit ETXTBSY.
        busy_home = tmp / "busy-home"
        (busy_home / ".local/bin").mkdir(parents=True)
        sleeper = busy_home / ".local/bin/ratrix"
        sleeper.write_text("#!/usr/bin/env bash\nexec sleep 30\n", encoding="utf-8")
        sleeper.chmod(0o755)
        proc = subprocess.Popen([str(sleeper)])
        try:
            res = run(tmp, busy_home, {"RATRIX_RELEASE_ARCHIVE_URL": archive.as_uri()})
        finally:
            proc.kill()
            proc.wait()
        if res.returncode != 0:
            raise ValidationError(f"update over running binary failed: {res.stderr.decode()}")
        check_installed(busy_home, "9.9.9")
        passed += 1

        # 4. Tampered archive fails closed and leaves the existing install untouched.
        bad_rel = tmp / "bad"
        bad_archive = _build_mock_release(bad_rel, "v9.9.9", "9.9.9")
        evil = _build_mock_release(tmp / "evil", "v9.9.9", "6.6.6")  # valid tar, different content
        bad_archive.write_bytes(evil.read_bytes())  # SHA256SUMS.txt still lists the original digest
        bad_home = tmp / "bad-home"
        bad_home.mkdir()
        res = run(tmp, bad_home, {"RATRIX_RELEASE_ARCHIVE_URL": bad_archive.as_uri()})
        if res.returncode == 0 or b"SHA-256 mismatch" not in res.stderr:
            raise ValidationError("tampered archive did not fail closed with SHA-256 mismatch")
        if (bad_home / ".local/bin/ratrix").exists():
            raise ValidationError("tampered archive was installed despite checksum failure")
        # Explicit opt-in bypass is honoured.
        res = run(tmp, bad_home, {"RATRIX_RELEASE_ARCHIVE_URL": bad_archive.as_uri()}, ["--skip-checksum"])
        if res.returncode != 0 or not (bad_home / ".local/bin/ratrix").is_file():
            raise ValidationError(f"--skip-checksum did not install: {res.stderr.decode()}")
        passed += 1

        # 5. Missing checksum entry fails closed.
        (rel / "SHA256SUMS.txt").write_text("0" * 64 + "  other-file.tar.gz\n", encoding="utf-8")
        miss_home = tmp / "miss-home"
        miss_home.mkdir()
        res = run(tmp, miss_home, {"RATRIX_RELEASE_ARCHIVE_URL": archive.as_uri()})
        if res.returncode == 0 or (miss_home / ".local/bin/ratrix").exists():
            raise ValidationError("missing checksum entry did not fail closed")
        passed += 1

        # 6. Unsupported architecture is rejected before any download.
        fake_bin = tmp / "fakebin"
        fake_bin.mkdir()
        uname = fake_bin / "uname"
        uname.write_text("#!/usr/bin/env bash\necho aarch64\n", encoding="utf-8")
        uname.chmod(0o755)
        arch_home = tmp / "arch-home"
        arch_home.mkdir()
        res = run(tmp, arch_home, {"RATRIX_RELEASE_ARCHIVE_URL": archive.as_uri()}, path_prefix=fake_bin)
        if res.returncode == 0 or b"unsupported architecture" not in res.stderr:
            raise ValidationError("unsupported architecture was not rejected")
        passed += 1

    return passed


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
            suites_passed = validate_repo(REPO_ROOT)
            print(f"validate_packaging.py: ALL PACKAGING CHECKS PASSED ({suites_passed}/{suites_passed} suites)")
    except ValidationError as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
