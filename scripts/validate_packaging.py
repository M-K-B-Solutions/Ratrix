#!/usr/bin/env python3
"""Deterministic validator for Ratrix GitHub-hosted Linux packaging."""

from __future__ import annotations

import argparse
import base64
import os
import pathlib
import re
import shutil
import stat
import subprocess
import sys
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
        "actions/configure-pages@v5",
        "actions/upload-pages-artifact@v4",
        "actions/deploy-pages@v4",
    ):
        if tok not in rel_text:
            raise ValidationError(f"release.yml missing '{tok}'")

    if "peaceiris/actions-gh-pages" in rel_text:
        raise ValidationError("release.yml must not reference peaceiris/actions-gh-pages")

    snap_hits = list(root.glob("**/snapcraft.yaml")) + list(root.glob("packaging/snap*"))
    if snap_hits:
        raise ValidationError(f"Forbidden Snapcraft artifacts found: {snap_hits}")


def validate_repo(root: pathlib.Path) -> int:
    suites = (
        validate_linux_repos,
        validate_workflows_and_no_snap,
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

    if shutil.which("gpg") and shutil.which("base64"):
        _self_test_pages_gpg_signing(REPO_ROOT / "packaging/linux-repos/publish_pages_repo.sh")
        passed += 1

    print(f"validate_packaging.py --self-test: ALL PASSED ({passed}/{passed})")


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
