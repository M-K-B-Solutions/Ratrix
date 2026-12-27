#!/usr/bin/env python3
"""Disposable local Matrix (Continuwuity) + LiveKit SFU + MatrixRTC JWT + Element Web test stack for Ratrix.

Uses Python 3 standard library only (zero third-party pip packages).
Isolates all Ratrix state inside a disposable /tmp/ratrix-local-test-* directory
via XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_CACHE_HOME, XDG_STATE_HOME,
RATRIX_STORE_DIR, and RATRIX_CACHE_DIR — never touching ~/.config/ratrix,
~/.local/share/ratrix, or ~/.local/state/ratrix.

Modes:
  --mode auto         Boot stack, provision accounts/rooms, run live API + headless
                      Ratrix audit checks unattended, then tear down everything.
  --mode interactive  Boot stack, provision accounts/rooms (unencrypted + encrypted),
                      print login credentials and room IDs, and launch 1 Ratrix GUI
                      client (or 2 isolated GUI clients with --dual-client / --clients 2,
                      where Element Web defaults off unless --with-element-web is set).
                      No auto-kill timeout, Enter prompts, or sampling; tears down all
                      child PIDs and containers cleanly on exit/SIGINT/SIGTERM.
  --mode audit        Boot stack (including local Element Web by default) and run
                      ratrix_live_audit.py in interactive mode against the isolated
                      XDG sandbox, then tear down everything on exit.
  --self-test         Offline deterministic unit tests (zero containers required).
"""

from __future__ import annotations

import argparse
import base64
import copy
import datetime as dt
import hashlib
import hmac
import http.server
import io
import json
import math
import os
import re
import secrets
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import wave
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple


SUPPORTED_RUNTIMES: Tuple[str, ...] = ("kiri", "docker", "podman")
DEFAULT_CONTINUWUITY_IMAGE = "forgejo.ellis.link/continuwuation/continuwuity:latest"
DEFAULT_LIVEKIT_IMAGE = "livekit/livekit-server:latest"
DEFAULT_ELEMENT_IMAGE = "vectorim/element-web:latest"
DEFAULT_SERVER_NAME = "localhost"
DEFAULT_BIND_HOST = "127.0.0.1"
DEFAULT_HS_PORT = 8008
DEFAULT_LIVEKIT_PORT = 7880
DEFAULT_JWT_PORT = 8088
DEFAULT_ELEMENT_PORT = 8080
DEFAULT_LIVEKIT_ISSUER = "devkey"
DEFAULT_LIVEKIT_SIGNING_KEY: bytes = b"secret"
VOICE_ROOM_CUSTOM_TYPE = "org.matrix.msc3417.call"
DEFAULT_MATRIX_RTC_SLOT_ID = "m.call#ROOM"
CONTAINER_PREFIX = "ratrix-test-"

# Matches crates/ratrix-core/src/backend/sdk.rs build_matrix_rtc_power_level_override()
MATRIX_RTC_POWER_LEVELS_OVERRIDE: Dict[str, Any] = {
    "events": {
        "m.room.name": 50,
        "m.room.power_levels": 100,
        "m.room.history_visibility": 100,
        "m.room.canonical_alias": 50,
        "m.room.avatar": 50,
        "m.room.tombstone": 100,
        "m.room.server_acl": 100,
        "m.room.encryption": 100,
        "org.matrix.msc3401.call.member": 0,
        "m.call.member": 0,
    }
}


# ---------------------------------------------------------------------------
# Base64url & HS256 LiveKit JWT Helpers
# ---------------------------------------------------------------------------


def _b64url_encode(data: bytes) -> str:
    return base64.urlsafe_b64encode(data).rstrip(b"=").decode("ascii")


def _b64url_decode(segment: str) -> bytes:
    pad = "=" * ((4 - (len(segment) % 4)) % 4)
    return base64.urlsafe_b64decode((segment + pad).encode("ascii"))


def mint_livekit_jwt(
    issuer: str,
    signing_key: bytes,
    identity: str,
    room: str,
    ttl_secs: int = 3600,
    now: Optional[int] = None,
    name: Optional[str] = None,
) -> str:
    """Mint a valid HS256 LiveKit access JWT granting roomJoin/publish/subscribe/data."""
    if not issuer.strip():
        raise ValueError("issuer must be non-empty")
    if not signing_key or not signing_key.strip():
        raise ValueError("signing_key must be non-empty")
    if not identity.strip():
        raise ValueError("identity must be non-empty")
    if not room.strip():
        raise ValueError("room must be non-empty")

    issued_at = int(time.time()) if now is None else int(now)
    header = {"alg": "HS256", "typ": "JWT"}
    payload = {
        "iss": issuer,
        "sub": identity,
        "name": name or identity,
        "jti": identity,
        "nbf": issued_at,
        "iat": issued_at,
        "exp": issued_at + int(ttl_secs),
        "video": {
            "roomJoin": True,
            "room": room,
            "canPublish": True,
            "canSubscribe": True,
            "canPublishData": True,
        },
    }
    header_b64 = _b64url_encode(
        json.dumps(header, separators=(",", ":"), sort_keys=True).encode("utf-8")
    )
    payload_b64 = _b64url_encode(
        json.dumps(payload, separators=(",", ":"), sort_keys=True).encode("utf-8")
    )
    signing_input = f"{header_b64}.{payload_b64}".encode("ascii")
    sig = hmac.new(signing_key, signing_input, hashlib.sha256).digest()
    sig_b64 = _b64url_encode(sig)
    return f"{header_b64}.{payload_b64}.{sig_b64}"


def verify_livekit_jwt(
    encoded_jwt: str,
    signing_key: bytes,
    now: Optional[int] = None,
) -> Dict[str, Any]:
    """Verify an HS256 LiveKit JWT signature and expiration, returning its payload."""
    parts = encoded_jwt.split(".")
    if len(parts) != 3:
        raise ValueError("JWT must have exactly 3 dot-separated segments")
    header_b64, payload_b64, sig_b64 = parts
    header = json.loads(_b64url_decode(header_b64).decode("utf-8"))
    if header.get("alg") != "HS256":
        raise ValueError(f"Unsupported JWT alg: {header.get('alg')!r}")

    signing_input = f"{header_b64}.{payload_b64}".encode("ascii")
    expected_sig = hmac.new(
        signing_key, signing_input, hashlib.sha256
    ).digest()
    actual_sig = _b64url_decode(sig_b64)
    if not hmac.compare_digest(expected_sig, actual_sig):
        raise ValueError("JWT HMAC-SHA256 signature verification failed")

    payload = json.loads(_b64url_decode(payload_b64).decode("utf-8"))
    check_now = int(time.time()) if now is None else int(now)
    exp = payload.get("exp")
    if isinstance(exp, (int, float)) and check_now >= int(exp):
        raise ValueError(f"JWT expired at {exp} (now={check_now})")
    nbf = payload.get("nbf")
    if isinstance(nbf, (int, float)) and check_now < int(nbf):
        raise ValueError(f"JWT not valid before {nbf} (now={check_now})")
    return payload


# ---------------------------------------------------------------------------
# .well-known & Continuwuity Config Helpers
# ---------------------------------------------------------------------------


def build_well_known_client_json(
    homeserver_url: str,
    jwt_service_url: str,
) -> Dict[str, Any]:
    """Build the Matrix /.well-known/matrix/client JSON expected by Ratrix MSC4143."""
    return {
        "m.homeserver": {
            "base_url": homeserver_url.rstrip("/"),
        },
        "org.matrix.msc4143.rtc_foci": [
            {
                "type": "livekit",
                "livekit_service_url": jwt_service_url.rstrip("/"),
            }
        ],
    }


def build_continuwuity_well_known_env(
    homeserver_url: str,
    jwt_service_url: str,
) -> str:
    """Build Figment inline-table string for CONTINUWUITY_WELL_KNOWN.

    Continuwuity parses CONTINUWUITY_WELL_KNOWN via Figment's TOML-like inline
    dict syntax (`rtc_foci`) and serves `m.homeserver.base_url` plus MSC4143
    `org.matrix.msc4143.rtc_foci` at `/.well-known/matrix/client`.
    """
    hs = homeserver_url.rstrip("/").replace('"', '\\"')
    jwt = jwt_service_url.rstrip("/").replace('"', '\\"')
    return (
        f'{{client="{hs}",'
        f'rtc_foci=[{{type="livekit",livekit_service_url="{jwt}"}}]}}'
    )


def build_continuwuity_matrix_rtc_foci_env(jwt_service_url: str) -> str:
    """Build Figment list string for CONTINUWUITY_MATRIX_RTC__FOCI."""
    jwt = jwt_service_url.rstrip("/").replace('"', '\\"')
    return f'[{{type="livekit",livekit_service_url="{jwt}"}}]'


# ---------------------------------------------------------------------------
# XDG Isolation & Manifest Helpers
# ---------------------------------------------------------------------------


def create_isolated_run_layout(
    base_dir: str = "/tmp",
    prefix: Optional[str] = None,
) -> Dict[str, Path]:
    """Create a disposable /tmp/ratrix-local-test-* layout with isolated XDG dirs."""
    ts = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    dir_prefix = prefix or f"ratrix-local-test-{ts}-"
    run_dir = Path(tempfile.mkdtemp(prefix=dir_prefix, dir=base_dir)).resolve()
    xdg_root = run_dir / "xdg"
    xdg_config = xdg_root / "config"
    xdg_data = xdg_root / "data"
    xdg_cache = xdg_root / "cache"
    xdg_state = xdg_root / "state"
    store_dir = xdg_data / "ratrix" / "session"
    public_cache_dir = xdg_cache / "ratrix" / "public_media"
    diagnostic_log_dir = xdg_state / "ratrix" / "logs"
    db_dir = run_dir / "continuwuity-db"
    audit_dir = run_dir / "audit"

    for d in (
        xdg_config,
        xdg_data,
        xdg_cache,
        xdg_state,
        store_dir,
        public_cache_dir,
        diagnostic_log_dir,
        db_dir,
        audit_dir,
    ):
        d.mkdir(parents=True, exist_ok=True)

    # Allow non-root container UIDs (e.g., Continuwuity UID 1000) to write DB files.
    try:
        os.chmod(run_dir, 0o755)
        os.chmod(db_dir, 0o777)
    except OSError:
        pass

    return {
        "run_dir": run_dir,
        "xdg_root": xdg_root,
        "xdg_config": xdg_config,
        "xdg_data": xdg_data,
        "xdg_cache": xdg_cache,
        "xdg_state": xdg_state,
        "store_dir": store_dir,
        "public_cache_dir": public_cache_dir,
        "diagnostic_log_path": diagnostic_log_dir / "ratrix-session.log",
        "ratrix_stdout_log_path": run_dir / "ratrix-stdout.log",
        "element_config_path": run_dir / "element-config.json",
        "db_dir": db_dir,
        "audit_dir": audit_dir,
        "manifest_path": run_dir / "stack_manifest.json",
    }


def _path_is_within(child: Path, parent: Path) -> bool:
    try:
        child.resolve().relative_to(parent.resolve())
        return True
    except ValueError:
        return False


def build_isolated_xdg_env(
    xdg_root: Path,
    base_env: Optional[Dict[str, str]] = None,
    home_dir: Optional[Path] = None,
) -> Dict[str, str]:
    """Return an environment dict pinning XDG + Ratrix store/cache strictly inside xdg_root."""
    root = Path(xdg_root).resolve()
    xdg_config = root / "config"
    xdg_data = root / "data"
    xdg_cache = root / "cache"
    xdg_state = root / "state"
    store_dir = xdg_data / "ratrix" / "session"
    public_cache_dir = xdg_cache / "ratrix" / "public_media"

    real_home = (home_dir or Path.home()).resolve()
    forbidden_roots = (
        real_home / ".config" / "ratrix",
        real_home / ".local" / "share" / "ratrix",
        real_home / ".local" / "state" / "ratrix",
    )
    for candidate in (root, xdg_config, xdg_data, xdg_cache, xdg_state, store_dir, public_cache_dir):
        for forbidden in forbidden_roots:
            if _path_is_within(candidate, forbidden) or _path_is_within(forbidden, candidate):
                raise ValueError(
                    f"Refusing non-isolated path {candidate}: overlaps user profile {forbidden}"
                )

    env = dict(base_env if base_env is not None else os.environ)
    env["XDG_CONFIG_HOME"] = str(xdg_config)
    env["XDG_DATA_HOME"] = str(xdg_data)
    env["XDG_CACHE_HOME"] = str(xdg_cache)
    env["XDG_STATE_HOME"] = str(xdg_state)
    env["RATRIX_STORE_DIR"] = str(store_dir)
    env["RATRIX_CACHE_DIR"] = str(public_cache_dir)
    return env


def build_stack_manifest(
    *,
    runtime: str,
    run_dir: Path,
    xdg_root: Path,
    homeserver_url: str,
    server_name: str,
    livekit_url: str,
    jwt_service_url: str,
    registration_token: str,
    containers: List[str],
    accounts: Dict[str, Dict[str, str]],
    rooms: Dict[str, str],
    element_web_url: Optional[str] = None,
    diagnostic_log_path: Optional[Path] = None,
) -> Dict[str, Any]:
    """Construct the JSON manifest written to <run_dir>/stack_manifest.json."""
    resolved_log_path = (
        str(diagnostic_log_path)
        if diagnostic_log_path is not None
        else str(Path(xdg_root) / "state" / "ratrix" / "logs" / "ratrix-session.log")
    )
    return {
        "created_at": dt.datetime.now(dt.timezone.utc).isoformat(),
        "runtime": runtime,
        "run_dir": str(run_dir),
        "xdg_root": str(xdg_root),
        "diagnostic_log_path": resolved_log_path,
        "homeserver_url": homeserver_url,
        "server_name": server_name,
        "livekit_url": livekit_url,
        "jwt_service_url": jwt_service_url,
        "element_web_url": element_web_url,
        "registration_token": registration_token,
        "well_known_client": build_well_known_client_json(
            homeserver_url, jwt_service_url
        ),
        "containers": list(containers),
        "accounts": accounts,
        "rooms": rooms,
    }


DEFAULT_SAVE_LOGS_DIR = "/tmp/ratrix-last-run"


def redact_manifest_for_log_archive(manifest: Dict[str, Any]) -> Dict[str, Any]:
    """Return a copy of stack_manifest with ephemeral passwords/tokens redacted."""
    redacted = copy.deepcopy(manifest)
    if "registration_token" in redacted and redacted["registration_token"]:
        redacted["registration_token"] = "<redacted-ephemeral>"
    accounts = redacted.get("accounts")
    if isinstance(accounts, dict):
        for acct in accounts.values():
            if isinstance(acct, dict) and "password" in acct and acct["password"]:
                acct["password"] = "<redacted-ephemeral>"
    redacted["credentials_note"] = "ephemeral local test passwords redacted"
    return redacted


def preserve_run_logs(
    layout: Dict[str, Path],
    save_logs_dir: Path,
) -> List[Path]:
    """Copy diagnostic logs and redacted manifest into save_logs_dir, replacing any prior run."""
    target_dir = Path(save_logs_dir)
    if target_dir.exists():
        shutil.rmtree(target_dir, ignore_errors=True)
    target_dir.mkdir(parents=True, exist_ok=True)

    saved: List[Path] = []

    def _copy_if_exists(src: Optional[Path], dest_name: str) -> None:
        if src is not None and src.is_file():
            dst = target_dir / dest_name
            shutil.copy2(src, dst)
            saved.append(dst)

    diag_log = layout.get("diagnostic_log_path")
    _copy_if_exists(diag_log, "ratrix-session.log")
    _copy_if_exists(layout.get("ratrix_stdout_log_path"), "ratrix-stdout.log")
    run_dir = layout.get("run_dir")
    if run_dir is not None:
        _copy_if_exists(run_dir / "ratrix-bob-stdout.log", "ratrix-bob-stdout.log")
        _copy_if_exists(
            run_dir / "xdg-bob" / "state" / "ratrix" / "logs" / "ratrix-session.log",
            "ratrix-bob-session.log",
        )

    audit_dir = layout.get("audit_dir")
    if audit_dir is not None and audit_dir.is_dir():
        _copy_if_exists(audit_dir / "ratrix.log", "audit-ratrix.log")
        _copy_if_exists(audit_dir / "report.json", "audit-report.json")

    manifest_path = layout.get("manifest_path")
    if manifest_path is not None and manifest_path.is_file():
        try:
            raw_manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
            redacted = redact_manifest_for_log_archive(raw_manifest)
            dst_manifest = target_dir / "stack_manifest.json"
            dst_manifest.write_text(json.dumps(redacted, indent=2) + "\n", encoding="utf-8")
            saved.append(dst_manifest)
        except Exception:
            pass

    return saved


def check_binary_freshness(
    bin_path: Path,
    crates_dir: Optional[Path] = None,
    root_cargo_toml: Optional[Path] = None,
) -> Tuple[bool, Optional[Path], Optional[float], Optional[float]]:
    """Check whether bin_path is at least as new as all *.rs / Cargo.toml files under crates/."""
    if not bin_path.exists():
        return False, None, None, None
    bin_mtime = bin_path.stat().st_mtime
    repo_root = Path(__file__).resolve().parent.parent
    c_dir = crates_dir if crates_dir is not None else (repo_root / "crates")
    r_toml = root_cargo_toml if root_cargo_toml is not None else (repo_root / "Cargo.toml")

    newest_path: Optional[Path] = None
    newest_mtime: Optional[float] = None

    def _consider(p: Path) -> None:
        nonlocal newest_path, newest_mtime
        try:
            mt = p.stat().st_mtime
        except OSError:
            return
        if newest_mtime is None or mt > newest_mtime:
            newest_mtime = mt
            newest_path = p

    if r_toml.is_file():
        _consider(r_toml)
    if c_dir.is_dir():
        for p in c_dir.rglob("*"):
            if p.is_file() and (p.suffix == ".rs" or p.name == "Cargo.toml"):
                _consider(p)

    if newest_mtime is not None and bin_mtime < newest_mtime:
        return False, newest_path, bin_mtime, newest_mtime
    return True, newest_path, bin_mtime, newest_mtime


def warn_if_binary_stale(
    bin_path: Path,
    crates_dir: Optional[Path] = None,
    root_cargo_toml: Optional[Path] = None,
) -> bool:
    """Print a clear warning if bin_path is older than Rust sources; returns True if stale."""
    is_fresh, newest_src, _bin_mt, _src_mt = check_binary_freshness(
        bin_path, crates_dir=crates_dir, root_cargo_toml=root_cargo_toml
    )
    if not is_fresh and newest_src is not None:
        print(
            f"[stack] WARNING: Selected binary {bin_path} is older than {newest_src}!\n"
            f"[stack]          You may be testing a stale build. Refresh it with:\n"
            f"[stack]            cargo build --release -p ratrix\n"
            f"[stack]          Or pass: --binary target/debug/ratrix",
            file=sys.stderr,
            flush=True,
        )
        return True
    return False


# ---------------------------------------------------------------------------
# Container Runtime Detection & Command Builders
# ---------------------------------------------------------------------------


def detect_container_runtime(
    preferred: Optional[str] = None,
    which_fn: Callable[[str], Optional[str]] = shutil.which,
) -> str:
    """Detect kiri, docker, or podman on PATH (preferring kiri when present)."""
    if preferred is not None:
        norm = preferred.strip().lower()
        if norm not in SUPPORTED_RUNTIMES:
            raise ValueError(
                f"Unsupported container runtime {preferred!r}; choose from {SUPPORTED_RUNTIMES}"
            )
        if which_fn(norm) is None:
            raise RuntimeError(f"Requested container runtime '{norm}' not found on PATH")
        return norm

    for candidate in SUPPORTED_RUNTIMES:
        if which_fn(candidate) is not None:
            return candidate
    raise RuntimeError(
        "No supported container runtime found on PATH (checked: kiri, docker, podman)"
    )


def build_continuwuity_run_cmd(
    *,
    runtime: str,
    container_name: str,
    image: str,
    host: str,
    port: int,
    db_dir: Path,
    server_name: str,
    registration_token: str,
    well_known_env: str,
    jwt_service_url: Optional[str] = None,
    use_host_network: bool = True,
) -> List[str]:
    """Construct container CLI command to launch Continuwuity."""
    if not container_name.startswith(CONTAINER_PREFIX):
        raise ValueError(f"Container name must start with '{CONTAINER_PREFIX}': {container_name}")
    cmd: List[str] = [runtime, "run", "-d", "--name", container_name]
    if use_host_network:
        cmd.extend(["--network", "host"])
    else:
        cmd.extend(["-p", f"{host}:{port}:{port}"])

    env_pairs = [
        ("CONTINUWUITY_SERVER_NAME", server_name),
        ("CONTINUWUITY_ADDRESS", host),
        ("CONTINUWUITY_PORT", str(port)),
        ("CONTINUWUITY_DATABASE_PATH", "/var/lib/continuwuity"),
        ("CONTINUWUITY_ALLOW_FEDERATION", "false"),
        ("CONTINUWUITY_ALLOW_REGISTRATION", "true"),
        ("CONTINUWUITY_REGISTRATION_TOKEN", registration_token),
        ("CONTINUWUITY_WELL_KNOWN", well_known_env),
    ]
    if jwt_service_url:
        env_pairs.append(
            (
                "CONTINUWUITY_MATRIX_RTC__FOCI",
                build_continuwuity_matrix_rtc_foci_env(jwt_service_url),
            )
        )
    for k, v in env_pairs:
        cmd.extend(["-e", f"{k}={v}"])

    cmd.extend(["-v", f"{Path(db_dir).resolve()}:/var/lib/continuwuity"])
    cmd.append(image)
    return cmd


def build_livekit_run_cmd(
    *,
    runtime: str,
    container_name: str,
    image: str,
    host: str,
    port: int = DEFAULT_LIVEKIT_PORT,
    use_host_network: bool = True,
) -> List[str]:
    """Construct container CLI command to launch LiveKit SFU in --dev mode."""
    if not container_name.startswith(CONTAINER_PREFIX):
        raise ValueError(f"Container name must start with '{CONTAINER_PREFIX}': {container_name}")
    cmd: List[str] = [runtime, "run", "-d", "--name", container_name]
    if use_host_network:
        cmd.extend(["--network", "host"])
    else:
        cmd.extend(["-p", f"{host}:{port}:{port}"])
    cmd.append(image)
    cmd.extend(["--dev", "--bind", host])
    if port != DEFAULT_LIVEKIT_PORT:
        cmd.extend(["--port", str(port)])
    return cmd


def build_element_web_config(
    homeserver_url: str,
    server_name: str,
    jwt_service_url: str,
    livekit_url: str,
) -> Dict[str, Any]:
    """Build isolated Element Web config.json targeting the local Matrix + MatrixRTC stack."""
    hs = homeserver_url.rstrip("/")
    jwt = jwt_service_url.rstrip("/")
    lk = livekit_url.rstrip("/")
    return {
        "default_server_config": {
            "m.homeserver": {
                "base_url": hs,
                "server_name": server_name,
            }
        },
        "brand": "Element (Ratrix Local)",
        "disable_guests": True,
        "disable_3pid_login": True,
        "disable_custom_urls": False,
        "show_labs_settings": True,
        "features": {
            "feature_group_calls": True,
            "feature_video_rooms": True,
            "feature_element_call_video_rooms": True,
        },
        "element_call": {
            "use_exclusively": True,
            "participant_limit": 8,
            "brand": "Element Call (Local)",
            "livekit_service_url": jwt,
            "livekit_url": lk,
        },
        "integrations_ui_url": "",
        "integrations_rest_url": "",
        "integrations_widgets_urls": [],
        "room_directory": {
            "servers": [server_name],
        },
    }


def build_element_web_run_cmd(
    *,
    runtime: str,
    container_name: str,
    image: str,
    host: str,
    port: int = DEFAULT_ELEMENT_PORT,
    config_path: Path,
) -> List[str]:
    """Construct container CLI command to launch Element Web with read-only /app/config.json."""
    if not container_name.startswith(CONTAINER_PREFIX):
        raise ValueError(f"Container name must start with '{CONTAINER_PREFIX}': {container_name}")
    return [
        runtime,
        "run",
        "-d",
        "--name",
        container_name,
        "-p",
        f"{host}:{port}:80",
        "-v",
        f"{Path(config_path).resolve()}:/app/config.json:ro",
        image,
    ]


def build_container_rm_cmd(runtime: str, container_name: str) -> List[str]:
    return [runtime, "rm", "-f", container_name]


def build_container_ps_stale_cmd(
    runtime: str, prefix: str = CONTAINER_PREFIX
) -> List[str]:
    return [runtime, "ps", "-aq", "--filter", f"name={prefix}"]


def build_container_ps_running_cmd(runtime: str, container_name: str) -> List[str]:
    return [runtime, "ps", "-q", "--filter", f"name={container_name}"]


def build_container_logs_cmd(
    runtime: str, container_name: str, tail: int = 200
) -> List[str]:
    return [runtime, "logs", "--tail", str(tail), container_name]


def cleanup_stale_containers(
    runtime: str,
    prefix: str = CONTAINER_PREFIX,
    run_fn: Optional[Callable[..., Any]] = None,
) -> List[str]:
    """Discover and remove any leftover `ratrix-test-*` containers before startup."""
    runner = run_fn or subprocess.run
    ps_cmd = build_container_ps_stale_cmd(runtime, prefix)
    try:
        res = runner(ps_cmd, capture_output=True, text=True, timeout=15.0, check=False)
    except Exception as exc:
        print(
            f"[stack] Warning: failed checking stale containers via {runtime}: {exc}",
            file=sys.stderr,
            flush=True,
        )
        return []
    if res.returncode != 0:
        detail = (res.stderr or res.stdout).strip()
        if detail:
            print(
                f"[stack] Warning: stale container check returned exit {res.returncode}: {detail}",
                file=sys.stderr,
                flush=True,
            )
        return []

    stale_ids = [line.strip() for line in res.stdout.splitlines() if line.strip()]
    if not stale_ids:
        return []

    # Best-effort name lookup so logs show human-readable container names alongside IDs.
    id_to_name: Dict[str, str] = {}
    try:
        name_res = runner(
            [runtime, "ps", "-a", "--filter", f"name={prefix}", "--format", "{{.ID}}\t{{.Names}}"],
            capture_output=True,
            text=True,
            timeout=10.0,
            check=False,
        )
        if name_res.returncode == 0:
            for line in name_res.stdout.splitlines():
                parts = line.strip().split("\t", 1)
                if len(parts) == 2 and parts[0] and parts[1]:
                    id_to_name[parts[0]] = parts[1]
    except Exception:
        pass

    display_names = [
        f"{id_to_name[cid]} ({cid})" if cid in id_to_name else cid
        for cid in stale_ids
    ]
    print(
        f"[stack] Found {len(stale_ids)} stale {prefix}* container(s): {', '.join(display_names)}; removing...",
        flush=True,
    )
    for cid in stale_ids:
        try:
            rm_res = runner(
                build_container_rm_cmd(runtime, cid),
                capture_output=True,
                text=True,
                timeout=15.0,
                check=False,
            )
            if rm_res.returncode != 0:
                detail = (rm_res.stderr or rm_res.stdout).strip()
                print(
                    f"[stack] Warning: failed removing stale container {cid} (exit={rm_res.returncode}): {detail}",
                    file=sys.stderr,
                    flush=True,
                )
        except Exception as exc:
            print(
                f"[stack] Warning: failed removing stale container {cid}: {exc}",
                file=sys.stderr,
                flush=True,
            )
    return stale_ids


def is_container_running(
    runtime: str,
    container_name: str,
    run_fn: Optional[Callable[..., Any]] = None,
) -> Tuple[bool, str]:
    """Check whether `container_name` is currently running according to the container runtime."""
    runner = run_fn or subprocess.run
    cmd = build_container_ps_running_cmd(runtime, container_name)
    try:
        res = runner(cmd, capture_output=True, text=True, timeout=10.0, check=False)
    except Exception as exc:
        return True, f"liveness check error ignored: {exc}"
    if res.returncode != 0:
        return True, f"liveness check exited {res.returncode}"
    if res.stdout.strip():
        return True, "running"
    return False, f"container '{container_name}' is not running"


def check_ports_available(
    host: str,
    ports: Sequence[Tuple[str, int, str]],
) -> None:
    """Verify every required local TCP port can be bound before starting containers."""
    family = socket.AF_INET6 if ":" in host else socket.AF_INET
    conflicts: List[str] = []
    for label, port, flag in ports:
        sock = socket.socket(family, socket.SOCK_STREAM)
        try:
            sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
            sock.bind((host, port))
        except OSError as exc:
            conflicts.append(
                f"{label} port {host}:{port} is already in use ({exc}); override with {flag}"
            )
        finally:
            sock.close()
    if conflicts:
        raise RuntimeError(
            "Pre-flight port check failed:\n  - " + "\n  - ".join(conflicts)
        )


# ---------------------------------------------------------------------------
# Built-In Python MatrixRTC JWT Focus Server (POST /sfu/get)
# ---------------------------------------------------------------------------


@dataclass
class JwtServerStats:
    requests_total: int = 0
    sfu_get_ok: int = 0
    sfu_get_errors: int = 0
    issued_rooms: List[str] = field(default_factory=list)
    issued_identities: List[str] = field(default_factory=list)


def _is_full_matrix_sfu_identity(value: str) -> bool:
    """Return True when value looks like `@user:server:DEVICE` (or `@user:server_DEVICE`)."""
    if not value.startswith("@"):
        return False
    if value.count(":") >= 2:
        user_part, dev_part = value.rsplit(":", 1)
        if ":" in user_part and dev_part and not dev_part.isdigit():
            return True
    if "_" in value:
        user_part, dev_part = value.rsplit("_", 1)
        if ":" in user_part and dev_part:
            return True
    return False


def resolve_openid_user_id(homeserver_url: str, access_token: str) -> Optional[str]:
    """Resolve a Matrix user_id (`@user:hs`) from an OpenID token via the federation userinfo API."""
    base = homeserver_url.rstrip("/")
    if not base or not access_token.strip():
        return None
    query = urllib.parse.urlencode({"access_token": access_token.strip()})
    url = f"{base}/_matrix/federation/v1/openid/userinfo?{query}"
    try:
        status, resp = http_json_request(url, method="GET", timeout=3.0)
    except Exception:
        return None
    if status == 200 and isinstance(resp, dict):
        sub = str(resp.get("sub", "")).strip()
        if sub.startswith("@"):
            return sub
    return None


class MatrixRtcJwtServer:
    """Stdlib threaded HTTP server implementing Ratrix's POST /sfu/get contract."""

    def __init__(
        self,
        host: str = DEFAULT_BIND_HOST,
        port: int = DEFAULT_JWT_PORT,
        livekit_url: str = f"ws://{DEFAULT_BIND_HOST}:{DEFAULT_LIVEKIT_PORT}",
        issuer: str = DEFAULT_LIVEKIT_ISSUER,
        signing_key: bytes = DEFAULT_LIVEKIT_SIGNING_KEY,
        ttl_secs: int = 3600,
        homeserver_url: Optional[str] = None,
        openid_user_resolver: Optional[Callable[[Dict[str, Any]], Optional[str]]] = None,
    ) -> None:
        self.host = host
        self.requested_port = port
        self.livekit_url = livekit_url
        self.issuer = issuer
        self.signing_key = signing_key
        self.ttl_secs = ttl_secs
        self.homeserver_url = homeserver_url
        self.openid_user_resolver = openid_user_resolver
        self.stats = JwtServerStats()
        self._lock = threading.Lock()
        self._httpd: Optional[http.server.ThreadingHTTPServer] = None
        self._thread: Optional[threading.Thread] = None

    def _resolve_user_from_openid(self, openid: Dict[str, Any]) -> Optional[str]:
        if self.openid_user_resolver is not None:
            resolved = self.openid_user_resolver(openid)
            if resolved and resolved.strip().startswith("@"):
                return resolved.strip()
            return None
        if self.homeserver_url:
            return resolve_openid_user_id(
                self.homeserver_url, str(openid.get("access_token", ""))
            )
        return None

    @property
    def port(self) -> int:
        if self._httpd is not None:
            return int(self._httpd.server_address[1])
        return self.requested_port

    @property
    def base_url(self) -> str:
        return f"http://{self.host}:{self.port}"

    def start(self) -> None:
        parent = self

        class _ReusableThreadingHTTPServer(http.server.ThreadingHTTPServer):
            allow_reuse_address = True
            daemon_threads = True

        class _Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, format: str, *args: Any) -> None:
                # Keep console clean during live audit & self-test runs.
                return

            def _send_cors_headers(self) -> None:
                self.send_header("Access-Control-Allow-Origin", "*")
                self.send_header("Access-Control-Allow-Methods", "GET, POST, OPTIONS")
                self.send_header(
                    "Access-Control-Allow-Headers", "Content-Type, Authorization"
                )

            def _send_json(self, status: int, body: Dict[str, Any]) -> None:
                raw = json.dumps(body).encode("utf-8")
                self.send_response(status)
                self._send_cors_headers()
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(raw)))
                self.end_headers()
                self.wfile.write(raw)

            def do_OPTIONS(self) -> None:  # noqa: N802
                self.send_response(204)
                self._send_cors_headers()
                self.send_header("Content-Length", "0")
                self.end_headers()

            def do_GET(self) -> None:  # noqa: N802
                path = urllib.parse.urlsplit(self.path).path
                if path == "/healthz":
                    self._send_json(
                        200,
                        {
                            "status": "ok",
                            "livekit_url": parent.livekit_url,
                        },
                    )
                    return
                self._send_json(
                    404, {"errcode": "M_NOT_FOUND", "error": f"Unknown path: {path}"}
                )

            def do_POST(self) -> None:  # noqa: N802
                path = urllib.parse.urlsplit(self.path).path
                if path != "/sfu/get":
                    self._send_json(
                        404, {"errcode": "M_NOT_FOUND", "error": f"Unknown path: {path}"}
                    )
                    return

                with parent._lock:
                    parent.stats.requests_total += 1

                content_length_raw = self.headers.get("Content-Length", "0")
                try:
                    content_length = int(content_length_raw)
                except ValueError:
                    with parent._lock:
                        parent.stats.sfu_get_errors += 1
                    self._send_json(
                        400,
                        {"errcode": "M_BAD_JSON", "error": "Invalid Content-Length"},
                    )
                    return

                raw_body = self.rfile.read(max(0, min(content_length, 1024 * 1024)))
                try:
                    req_json = json.loads(raw_body.decode("utf-8"))
                except (UnicodeDecodeError, json.JSONDecodeError):
                    with parent._lock:
                        parent.stats.sfu_get_errors += 1
                    self._send_json(
                        400, {"errcode": "M_BAD_JSON", "error": "Malformed JSON body"}
                    )
                    return

                if not isinstance(req_json, dict):
                    with parent._lock:
                        parent.stats.sfu_get_errors += 1
                    self._send_json(
                        400,
                        {"errcode": "M_BAD_JSON", "error": "JSON body must be an object"},
                    )
                    return

                # Support both modern MSC4195 (`room_id`, `slot_id`, `openid_token`, `member`)
                # and legacy lk-jwt-service (`room`, `device_id`, `openid_token`, `member`).
                room = str(req_json.get("room_id") or req_json.get("room") or "").strip()
                openid = req_json.get("openid_token")
                member = req_json.get("member")

                if not room:
                    with parent._lock:
                        parent.stats.sfu_get_errors += 1
                    self._send_json(
                        400,
                        {"errcode": "M_BAD_JSON", "error": "Missing room_id or room"},
                    )
                    return

                if (
                    not isinstance(openid, dict)
                    or not str(openid.get("access_token", "")).strip()
                    or not str(openid.get("matrix_server_name", "")).strip()
                ):
                    with parent._lock:
                        parent.stats.sfu_get_errors += 1
                    self._send_json(
                        400,
                        {
                            "errcode": "M_BAD_JSON",
                            "error": "Missing or incomplete openid_token",
                        },
                    )
                    return

                member_id = ""
                claimed_user = ""
                claimed_dev = ""
                if isinstance(member, dict):
                    member_id = str(member.get("id", "")).strip()
                    claimed_user = str(member.get("claimed_user_id", "")).strip()
                    claimed_dev = str(
                        member.get("claimed_device_id") or member.get("device_id") or ""
                    ).strip()
                legacy_dev = str(req_json.get("device_id", "")).strip()

                identity = ""
                if _is_full_matrix_sfu_identity(member_id):
                    identity = member_id
                else:
                    device_part = (
                        claimed_dev
                        or legacy_dev
                        or (
                            member_id
                            if member_id and not member_id.startswith("@")
                            else ""
                        )
                    )
                    user_part = ""
                    if claimed_user.startswith("@"):
                        user_part = claimed_user
                    elif member_id.startswith("@"):
                        user_part = member_id
                    else:
                        user_part = parent._resolve_user_from_openid(openid) or ""

                    if user_part and device_part:
                        identity = f"{user_part}:{device_part}"
                    elif user_part:
                        identity = user_part
                    elif member_id:
                        identity = member_id
                    elif legacy_dev:
                        identity = legacy_dev

                if not identity:
                    with parent._lock:
                        parent.stats.sfu_get_errors += 1
                    self._send_json(
                        400,
                        {
                            "errcode": "M_BAD_JSON",
                            "error": "Missing member identity claim",
                        },
                    )
                    return

                encoded_jwt = mint_livekit_jwt(
                    issuer=parent.issuer,
                    signing_key=parent.signing_key,
                    identity=identity,
                    room=room,
                    ttl_secs=parent.ttl_secs,
                )
                with parent._lock:
                    parent.stats.sfu_get_ok += 1
                    parent.stats.issued_rooms.append(room)
                    parent.stats.issued_identities.append(identity)

                self._send_json(
                    200,
                    {
                        "url": parent.livekit_url,
                        "jwt": encoded_jwt,
                    },
                )

        self._httpd = _ReusableThreadingHTTPServer((self.host, self.requested_port), _Handler)
        self._thread = threading.Thread(
            target=self._httpd.serve_forever,
            name="ratrix-jwt-focus-server",
            daemon=True,
        )
        self._thread.start()

    def stop(self) -> None:
        if self._httpd is not None:
            try:
                self._httpd.shutdown()
            except Exception:
                pass
            try:
                self._httpd.server_close()
            except Exception:
                pass
            self._httpd = None
        if self._thread is not None:
            self._thread.join(timeout=2.0)
            self._thread = None


# ---------------------------------------------------------------------------
# Minimal Stdlib Matrix Client-Server API Helpers & Synthetic WAV Builder
# ---------------------------------------------------------------------------


def http_json_request(
    url: str,
    *,
    method: str = "GET",
    body: Optional[Any] = None,
    raw_bytes: Optional[bytes] = None,
    content_type: str = "application/json",
    access_token: Optional[str] = None,
    timeout: float = 10.0,
) -> Tuple[int, Any]:
    """Perform an HTTP request via urllib.request and decode JSON (or raw bytes)."""
    headers: Dict[str, str] = {"Accept": "application/json"}
    data: Optional[bytes] = None
    if raw_bytes is not None:
        data = raw_bytes
        headers["Content-Type"] = content_type
    elif body is not None:
        data = json.dumps(body).encode("utf-8")
        headers["Content-Type"] = content_type
    if access_token:
        headers["Authorization"] = f"Bearer {access_token}"

    req = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=timeout) as resp:
            status = int(resp.status)
            raw = resp.read()
            ctype = resp.headers.get("Content-Type", "")
            if "json" in ctype.lower():
                return status, json.loads(raw.decode("utf-8"))
            try:
                return status, json.loads(raw.decode("utf-8"))
            except Exception:
                return status, raw
    except urllib.error.HTTPError as err:
        raw = err.read()
        try:
            parsed: Any = json.loads(raw.decode("utf-8"))
        except Exception:
            parsed = raw.decode("utf-8", errors="replace")
        return int(err.code), parsed


def generate_synthetic_voice_note_wav(
    duration_ms: int = 500,
    sample_rate_hz: int = 16_000,
    freq_hz: float = 440.0,
) -> Tuple[bytes, List[int]]:
    """Generate a valid 16 kHz mono 16-bit PCM WAV + MSC3245 waveform (0..1024)."""
    num_samples = max(1, int(sample_rate_hz * (duration_ms / 1000.0)))
    frames = bytearray()
    for i in range(num_samples):
        val = int(16000.0 * math.sin(2.0 * math.pi * freq_hz * (i / sample_rate_hz)))
        frames.extend(struct.pack("<h", val))

    buf = io.BytesIO()
    with wave.open(buf, "wb") as wf:
        wf.setnchannels(1)
        wf.setsampwidth(2)
        wf.setframerate(sample_rate_hz)
        wf.writeframes(bytes(frames))

    waveform = [128, 384, 640, 896, 768, 512, 384, 256]
    return buf.getvalue(), waveform


def build_msc3245_voice_note_content(
    *,
    mxc_url: str,
    filename: str,
    duration_ms: int,
    size_bytes: int,
    waveform: List[int],
    mime_type: str = "audio/wav",
) -> Dict[str, Any]:
    """Build exact MSC3245 + MSC1767 m.audio event content matching Ratrix sdk.rs."""
    return {
        "msgtype": "m.audio",
        "body": filename,
        "url": mxc_url,
        "info": {
            "mimetype": mime_type,
            "duration": int(duration_ms),
            "size": int(size_bytes),
        },
        "org.matrix.msc1767.audio": {
            "duration": int(duration_ms),
            "waveform": [int(v) for v in waveform],
        },
        "org.matrix.msc3245.voice": {},
    }


def register_matrix_user(
    homeserver_url: str,
    username: str,
    password: str,
    registration_token: str,
) -> Dict[str, str]:
    """Register a user via /_matrix/client/v3/register with UIAA registration_token flow."""
    base = homeserver_url.rstrip("/")
    url = f"{base}/_matrix/client/v3/register"
    base_payload: Dict[str, Any] = {
        "username": username,
        "password": password,
        "initial_device_display_name": "Ratrix Local Audit",
    }

    status, resp = http_json_request(url, method="POST", body=base_payload)
    if status == 200 and isinstance(resp, dict) and resp.get("access_token"):
        return {
            "username": username,
            "password": password,
            "user_id": str(resp["user_id"]),
            "device_id": str(resp.get("device_id", "")),
            "access_token": str(resp["access_token"]),
        }

    if status != 401 or not isinstance(resp, dict) or not resp.get("session"):
        raise RuntimeError(
            f"Unexpected registration UIAA initiation response for {username}: HTTP {status} {resp}"
        )

    session = str(resp["session"])
    stage_payload = dict(base_payload)
    stage_payload["auth"] = {
        "type": "m.login.registration_token",
        "token": registration_token,
        "session": session,
    }
    status, resp = http_json_request(url, method="POST", body=stage_payload)

    # Some Matrix homeservers require an additional `m.login.dummy` UIAA step after token check.
    if status == 401 and isinstance(resp, dict):
        flows = resp.get("flows") or []
        completed = set(resp.get("completed") or [])
        needs_dummy = any(
            "m.login.dummy" in (f.get("stages") or [])
            for f in flows
            if isinstance(f, dict)
        )
        if needs_dummy and "m.login.dummy" not in completed:
            dummy_payload = dict(base_payload)
            dummy_payload["auth"] = {
                "type": "m.login.dummy",
                "session": str(resp.get("session", session)),
            }
            status, resp = http_json_request(url, method="POST", body=dummy_payload)

    if status != 200 or not isinstance(resp, dict) or not resp.get("access_token"):
        raise RuntimeError(
            f"Failed registering user '{username}': HTTP {status} {resp}"
        )

    return {
        "username": username,
        "password": password,
        "user_id": str(resp["user_id"]),
        "device_id": str(resp.get("device_id", "")),
        "access_token": str(resp["access_token"]),
    }


def matrix_create_room(
    homeserver_url: str,
    access_token: str,
    payload: Dict[str, Any],
) -> str:
    url = f"{homeserver_url.rstrip('/')}/_matrix/client/v3/createRoom"
    status, resp = http_json_request(
        url, method="POST", body=payload, access_token=access_token
    )
    if status != 200 or not isinstance(resp, dict) or not resp.get("room_id"):
        raise RuntimeError(f"createRoom failed: HTTP {status} {resp}")
    return str(resp["room_id"])


def matrix_put_state(
    homeserver_url: str,
    access_token: str,
    room_id: str,
    event_type: str,
    state_key: str,
    content: Dict[str, Any],
) -> str:
    enc_room = urllib.parse.quote(room_id, safe="")
    enc_type = urllib.parse.quote(event_type, safe="")
    enc_key = urllib.parse.quote(state_key, safe="")
    url = (
        f"{homeserver_url.rstrip('/')}/_matrix/client/v3/rooms/"
        f"{enc_room}/state/{enc_type}/{enc_key}"
    )
    status, resp = http_json_request(
        url, method="PUT", body=content, access_token=access_token
    )
    if status != 200 or not isinstance(resp, dict):
        raise RuntimeError(
            f"PUT state {event_type}/{state_key} in {room_id} failed: HTTP {status} {resp}"
        )
    return str(resp.get("event_id", ""))


def matrix_get_state(
    homeserver_url: str,
    access_token: str,
    room_id: str,
    event_type: str,
    state_key: str,
) -> Dict[str, Any]:
    enc_room = urllib.parse.quote(room_id, safe="")
    enc_type = urllib.parse.quote(event_type, safe="")
    enc_key = urllib.parse.quote(state_key, safe="")
    url = (
        f"{homeserver_url.rstrip('/')}/_matrix/client/v3/rooms/"
        f"{enc_room}/state/{enc_type}/{enc_key}"
    )
    status, resp = http_json_request(url, method="GET", access_token=access_token)
    if status != 200 or not isinstance(resp, dict):
        raise RuntimeError(
            f"GET state {event_type}/{state_key} in {room_id} failed: HTTP {status} {resp}"
        )
    return resp


def matrix_join_room(
    homeserver_url: str,
    access_token: str,
    room_id: str,
) -> None:
    enc_room = urllib.parse.quote(room_id, safe="")
    url = f"{homeserver_url.rstrip('/')}/_matrix/client/v3/join/{enc_room}"
    status, resp = http_json_request(
        url, method="POST", body={}, access_token=access_token
    )
    if status != 200:
        raise RuntimeError(f"join {room_id} failed: HTTP {status} {resp}")


def matrix_set_m_direct(
    homeserver_url: str,
    access_token: str,
    own_user_id: str,
    peer_user_id: str,
    dm_room_id: str,
) -> None:
    enc_user = urllib.parse.quote(own_user_id, safe="")
    url = (
        f"{homeserver_url.rstrip('/')}/_matrix/client/v3/user/"
        f"{enc_user}/account_data/m.direct"
    )
    status, resp = http_json_request(
        url,
        method="PUT",
        body={peer_user_id: [dm_room_id]},
        access_token=access_token,
    )
    if status != 200:
        raise RuntimeError(f"set m.direct failed for {own_user_id}: HTTP {status} {resp}")


def extract_continuwuity_bootstrap_token(logs: str) -> Optional[str]:
    """Extract Continuwuity's one-time first-admin registration token from container logs."""
    clean = re.sub(r"\x1b\[[0-9;?]*[ -/]*[@-~]", "", logs)
    m = re.search(
        r"using\s+(?:the\s+)?registration\s+token\s+[\"'`]?([A-Za-z0-9_-]+)",
        clean,
        re.IGNORECASE,
    )
    return m.group(1).strip("\"'`.,:;!") if m else None


def build_unencrypted_test_room_payload(
    invite_user_ids: Sequence[str],
    name: str = "Ratrix Local Unencrypted",
    topic: str = "Unencrypted MatrixRTC & chat test room",
) -> Dict[str, Any]:
    """Build /createRoom payload for the unencrypted MatrixRTC test room."""
    return {
        "name": name,
        "topic": topic,
        "preset": "private_chat",
        "is_direct": False,
        "invite": list(invite_user_ids),
        "power_level_content_override": MATRIX_RTC_POWER_LEVELS_OVERRIDE,
    }


def build_encrypted_test_room_payload(
    invite_user_ids: Sequence[str],
    name: str = "Ratrix Local Encrypted",
    topic: str = "Encrypted (Megolm) MatrixRTC & chat test room",
) -> Dict[str, Any]:
    """Build /createRoom payload for the Megolm-encrypted MatrixRTC test room."""
    return {
        "name": name,
        "topic": topic,
        "preset": "private_chat",
        "is_direct": False,
        "invite": list(invite_user_ids),
        "power_level_content_override": MATRIX_RTC_POWER_LEVELS_OVERRIDE,
        "initial_state": [
            {
                "type": "m.room.encryption",
                "state_key": "",
                "content": {"algorithm": "m.megolm.v1.aes-sha2"},
            }
        ],
    }


def provision_accounts_and_rooms(
    homeserver_url: str,
    server_name: str,
    registration_token: str,
    alice_password: str,
    bob_password: str,
    first_user_token: Optional[str] = None,
) -> Tuple[Dict[str, Dict[str, str]], Dict[str, str]]:
    """Register @alice & @bob and provision Space, #general, voice lobby, unencrypted/encrypted MatrixRTC rooms, and DM."""
    alice = register_matrix_user(
        homeserver_url, "alice", alice_password, first_user_token or registration_token
    )
    bob = register_matrix_user(
        homeserver_url, "bob", bob_password, registration_token
    )

    alice_tok = alice["access_token"]
    bob_tok = bob["access_token"]
    bob_id = bob["user_id"]
    alice_id = alice["user_id"]

    space_id = matrix_create_room(
        homeserver_url,
        alice_tok,
        {
            "name": "v030-audit-space",
            "topic": "Ratrix v0.3.0 disposable local audit Space",
            "preset": "private_chat",
            "creation_content": {"type": "m.space"},
            "invite": [bob_id],
        },
    )

    general_id = matrix_create_room(
        homeserver_url,
        alice_tok,
        {
            "name": "general",
            "topic": "General text channel for Ratrix v0.3.0 audit",
            "preset": "private_chat",
            "is_direct": False,
            "invite": [bob_id],
            "power_level_content_override": MATRIX_RTC_POWER_LEVELS_OVERRIDE,
        },
    )

    lobby_id = matrix_create_room(
        homeserver_url,
        alice_tok,
        {
            "name": "lobby",
            "topic": "Voice & screenshare channel for Ratrix v0.3.0 audit",
            "preset": "private_chat",
            "is_direct": False,
            "creation_content": {"type": VOICE_ROOM_CUSTOM_TYPE},
            "invite": [bob_id],
            "power_level_content_override": MATRIX_RTC_POWER_LEVELS_OVERRIDE,
        },
    )

    # Link Space children with MSC1772 `order` keys ("O" < "g") + canonical `m.space.parent`.
    matrix_put_state(
        homeserver_url,
        alice_tok,
        space_id,
        "m.space.child",
        general_id,
        {"via": [server_name], "order": "O", "suggested": True},
    )
    matrix_put_state(
        homeserver_url,
        alice_tok,
        space_id,
        "m.space.child",
        lobby_id,
        {"via": [server_name], "order": "g", "suggested": True},
    )
    matrix_put_state(
        homeserver_url,
        alice_tok,
        general_id,
        "m.space.parent",
        space_id,
        {"via": [server_name], "canonical": True},
    )
    matrix_put_state(
        homeserver_url,
        alice_tok,
        lobby_id,
        "m.space.parent",
        space_id,
        {"via": [server_name], "canonical": True},
    )

    dm_id = matrix_create_room(
        homeserver_url,
        alice_tok,
        {
            "is_direct": True,
            "preset": "trusted_private_chat",
            "invite": [bob_id],
        },
    )

    unencrypted_room_id = matrix_create_room(
        homeserver_url,
        alice_tok,
        build_unencrypted_test_room_payload([bob_id]),
    )

    encrypted_room_id = matrix_create_room(
        homeserver_url,
        alice_tok,
        build_encrypted_test_room_payload([bob_id]),
    )

    for rid in (
        space_id,
        general_id,
        lobby_id,
        dm_id,
        unencrypted_room_id,
        encrypted_room_id,
    ):
        matrix_join_room(homeserver_url, bob_tok, rid)

    matrix_set_m_direct(homeserver_url, alice_tok, alice_id, bob_id, dm_id)
    matrix_set_m_direct(homeserver_url, bob_tok, bob_id, alice_id, dm_id)

    accounts = {"alice": alice, "bob": bob}
    rooms = {
        "space_id": space_id,
        "general_room_id": general_id,
        "voice_room_id": lobby_id,
        "dm_room_id": dm_id,
        "unencrypted_room_id": unencrypted_room_id,
        "encrypted_room_id": encrypted_room_id,
    }
    return accounts, rooms


# ---------------------------------------------------------------------------
# Readiness Polling & Container Lifecycle Manager
# ---------------------------------------------------------------------------


def wait_for_http_ok(
    url: str,
    timeout_s: float = 45.0,
    interval_s: float = 0.5,
    is_alive_fn: Optional[Callable[[], Tuple[bool, str]]] = None,
) -> Tuple[bool, str]:
    deadline = time.monotonic() + timeout_s
    last_err = "no response yet"
    while time.monotonic() < deadline:
        if is_alive_fn is not None:
            alive, alive_detail = is_alive_fn()
            if not alive:
                return False, f"container exited prematurely ({alive_detail})"
        try:
            status, body = http_json_request(url, method="GET", timeout=2.0)
            if status == 200:
                return True, f"HTTP 200 ({str(body)[:120]})"
            last_err = f"HTTP {status}: {str(body)[:120]}"
        except Exception as exc:
            last_err = f"{type(exc).__name__}: {exc}"
        time.sleep(interval_s)
    return False, last_err


def wait_for_tcp_port(
    host: str,
    port: int,
    timeout_s: float = 30.0,
    interval_s: float = 0.3,
    is_alive_fn: Optional[Callable[[], Tuple[bool, str]]] = None,
) -> Tuple[bool, str]:
    deadline = time.monotonic() + timeout_s
    last_err = "connection refused"
    while time.monotonic() < deadline:
        if is_alive_fn is not None:
            alive, alive_detail = is_alive_fn()
            if not alive:
                return False, f"container exited prematurely ({alive_detail})"
        try:
            with socket.create_connection((host, port), timeout=1.5):
                return True, f"{host}:{port} reachable"
        except OSError as exc:
            last_err = str(exc)
        time.sleep(interval_s)
    return False, last_err


def effective_client_count(args: argparse.Namespace) -> int:
    if getattr(args, "dual_client", False):
        return 2
    clients = int(getattr(args, "clients", 1) or 1)
    if clients not in (1, 2):
        raise ValueError(f"unsupported client count: {clients}")
    return clients


def should_start_element_web(args: argparse.Namespace) -> bool:
    if getattr(args, "no_element_web", False):
        return False
    if getattr(args, "with_element_web", False):
        return True
    if getattr(args, "dual_client", False):
        return False
    return getattr(args, "mode", "auto") in ("interactive", "audit") or getattr(
        args, "audit", False
    )


class LocalTestStack:
    """Manages Continuwuity, LiveKit SFU, built-in JWT server, optional Element Web, and /tmp cleanup."""

    def __init__(self, args: argparse.Namespace) -> None:
        self.args = args
        self.runtime = detect_container_runtime(args.runtime)
        self.suffix = f"{int(time.time())}-{secrets.token_hex(3)}"
        self.layout = create_isolated_run_layout()
        self.host = args.bind_host
        self.hs_port = args.hs_port
        self.livekit_port = args.livekit_port
        self.jwt_port = args.jwt_port
        self.element_port = args.element_port
        self.server_name = args.server_name
        self.registration_token = f"ratrix-reg-{secrets.token_hex(12)}"
        self.alice_password = args.alice_password or f"alice-{secrets.token_hex(6)}"
        self.bob_password = args.bob_password or f"bob-{secrets.token_hex(6)}"

        self.homeserver_url = f"http://{self.host}:{self.hs_port}"
        self.livekit_url = f"ws://{self.host}:{self.livekit_port}"
        self.jwt_service_url = f"http://{self.host}:{self.jwt_port}"
        self.element_web_enabled = should_start_element_web(args)
        self.element_web_url: Optional[str] = (
            f"http://{self.host}:{self.element_port}"
            if self.element_web_enabled
            else None
        )

        self.continuwuity_container = f"{CONTAINER_PREFIX}continuwuity-{self.suffix}"
        self.livekit_container = f"{CONTAINER_PREFIX}livekit-{self.suffix}"
        self.element_container = f"{CONTAINER_PREFIX}element-web-{self.suffix}"
        self.started_containers: List[str] = []

        self.jwt_server = MatrixRtcJwtServer(
            host=self.host,
            port=self.jwt_port,
            livekit_url=self.livekit_url,
            issuer=DEFAULT_LIVEKIT_ISSUER,
            signing_key=DEFAULT_LIVEKIT_SIGNING_KEY,
            homeserver_url=self.homeserver_url,
        )
        self.accounts: Dict[str, Dict[str, str]] = {}
        self.rooms: Dict[str, str] = {}
        self.manifest: Dict[str, Any] = {}
        self._torn_down = False

    def _run_container_cmd(self, cmd: Sequence[str], label: str) -> None:
        print(f"[stack] Starting {label}: {' '.join(cmd)}", flush=True)
        res = subprocess.run(cmd, capture_output=True, text=True, check=False)
        if res.returncode != 0:
            detail = (res.stderr or res.stdout).strip()
            raise RuntimeError(
                f"Failed to start {label} via {self.runtime} (exit={res.returncode}): {detail}"
            )

    def _dump_container_logs(self, container_name: str) -> str:
        try:
            res = subprocess.run(
                build_container_logs_cmd(self.runtime, container_name, tail=200),
                capture_output=True,
                text=True,
                timeout=10.0,
                check=False,
            )
            return "\n".join(part for part in (res.stdout, res.stderr) if part).strip()
        except Exception as exc:
            return f"<unable to read container logs: {exc}>"

    def start(self) -> None:
        use_host_network = not self.args.no_host_network and sys.platform.startswith("linux")

        # 0. Pre-flight stale container cleanup & port-free verification
        cleanup_stale_containers(self.runtime)
        required_ports: List[Tuple[str, int, str]] = [
            ("Continuwuity homeserver", self.hs_port, "--hs-port"),
            ("LiveKit SFU", self.livekit_port, "--livekit-port"),
            ("MatrixRTC JWT server", self.jwt_port, "--jwt-port"),
        ]
        if self.element_web_enabled:
            required_ports.append(("Element Web", self.element_port, "--element-port"))
        check_ports_available(self.host, required_ports)

        # 1. Start built-in Python MatrixRTC JWT focus server
        self.jwt_server.start()
        ok, detail = wait_for_http_ok(f"{self.jwt_service_url}/healthz", timeout_s=5.0)
        if not ok:
            raise RuntimeError(f"Built-in JWT server failed health check: {detail}")
        print(f"[stack] MatrixRTC JWT focus server ready at {self.jwt_service_url}", flush=True)

        # 2. Start Continuwuity Matrix homeserver
        well_known_env = build_continuwuity_well_known_env(
            self.homeserver_url, self.jwt_service_url
        )
        hs_cmd = build_continuwuity_run_cmd(
            runtime=self.runtime,
            container_name=self.continuwuity_container,
            image=self.args.continuwuity_image,
            host=self.host,
            port=self.hs_port,
            db_dir=self.layout["db_dir"],
            server_name=self.server_name,
            registration_token=self.registration_token,
            well_known_env=well_known_env,
            jwt_service_url=self.jwt_service_url,
            use_host_network=use_host_network,
        )
        self.started_containers.append(self.continuwuity_container)
        self._run_container_cmd(hs_cmd, "Continuwuity homeserver")

        versions_url = f"{self.homeserver_url}/_matrix/client/versions"
        ok, detail = wait_for_http_ok(
            versions_url,
            timeout_s=self.args.startup_timeout,
            is_alive_fn=lambda: is_container_running(self.runtime, self.continuwuity_container),
        )
        if not ok:
            logs = self._dump_container_logs(self.continuwuity_container)
            raise RuntimeError(
                f"Continuwuity did not become ready at {versions_url} ({detail}).\n"
                f"--- Continuwuity logs ---\n{logs}"
            )
        print(f"[stack] Continuwuity ready at {self.homeserver_url} ({detail})", flush=True)

        # 3. Start LiveKit SFU
        lk_cmd = build_livekit_run_cmd(
            runtime=self.runtime,
            container_name=self.livekit_container,
            image=self.args.livekit_image,
            host=self.host,
            port=self.livekit_port,
            use_host_network=use_host_network,
        )
        self.started_containers.append(self.livekit_container)
        self._run_container_cmd(lk_cmd, "LiveKit SFU")

        ok, detail = wait_for_tcp_port(
            self.host,
            self.livekit_port,
            timeout_s=self.args.startup_timeout,
            is_alive_fn=lambda: is_container_running(self.runtime, self.livekit_container),
        )
        if not ok:
            logs = self._dump_container_logs(self.livekit_container)
            raise RuntimeError(
                f"LiveKit SFU port {self.host}:{self.livekit_port} unreachable ({detail}).\n"
                f"--- LiveKit logs ---\n{logs}"
            )
        print(f"[stack] LiveKit SFU ready at {self.livekit_url} ({detail})", flush=True)

        # 3b. Start optional Element Web container (default in --mode interactive)
        if self.element_web_enabled:
            ew_cfg = build_element_web_config(
                self.homeserver_url,
                self.server_name,
                self.jwt_service_url,
                self.livekit_url,
            )
            ew_cfg_path = self.layout["element_config_path"]
            ew_cfg_path.write_text(json.dumps(ew_cfg, indent=2) + "\n", encoding="utf-8")
            try:
                os.chmod(ew_cfg_path, 0o644)
            except OSError:
                pass
            ew_cmd = build_element_web_run_cmd(
                runtime=self.runtime,
                container_name=self.element_container,
                image=self.args.element_image,
                host=self.host,
                port=self.element_port,
                config_path=ew_cfg_path,
            )
            self.started_containers.append(self.element_container)
            self._run_container_cmd(ew_cmd, "Element Web")
            ok, detail = wait_for_http_ok(
                f"{self.element_web_url}/config.json",
                timeout_s=self.args.startup_timeout,
                is_alive_fn=lambda: is_container_running(self.runtime, self.element_container),
            )
            if not ok:
                logs = self._dump_container_logs(self.element_container)
                raise RuntimeError(
                    f"Element Web did not become ready at {self.element_web_url}/config.json ({detail}).\n"
                    f"--- Element Web logs ---\n{logs}"
                )
            print(f"[stack] Element Web ready at {self.element_web_url} ({detail})", flush=True)

        # 4. Provision accounts, Space, Text channel, Voice channel, DM, and manifest
        bootstrap_token: Optional[str] = None
        for _ in range(25):
            bootstrap_token = extract_continuwuity_bootstrap_token(
                self._dump_container_logs(self.continuwuity_container)
            )
            if bootstrap_token:
                break
            time.sleep(0.2)
        if bootstrap_token:
            print("[stack] Detected Continuwuity first-admin bootstrap token from container logs", flush=True)
        print("[stack] Provisioning @alice:localhost, @bob:localhost, Space, channels & DM...", flush=True)
        self.accounts, self.rooms = provision_accounts_and_rooms(
            homeserver_url=self.homeserver_url,
            server_name=self.server_name,
            registration_token=self.registration_token,
            alice_password=self.alice_password,
            bob_password=self.bob_password,
            first_user_token=bootstrap_token,
        )
        self.manifest = build_stack_manifest(
            runtime=self.runtime,
            run_dir=self.layout["run_dir"],
            xdg_root=self.layout["xdg_root"],
            homeserver_url=self.homeserver_url,
            server_name=self.server_name,
            livekit_url=self.livekit_url,
            jwt_service_url=self.jwt_service_url,
            registration_token=self.registration_token,
            containers=self.started_containers,
            accounts=self.accounts,
            rooms=self.rooms,
            element_web_url=self.element_web_url,
            diagnostic_log_path=self.layout["diagnostic_log_path"],
        )
        self.layout["manifest_path"].write_text(
            json.dumps(self.manifest, indent=2) + "\n", encoding="utf-8"
        )
        print(f"[stack] Manifest saved to {self.layout['manifest_path']}", flush=True)

    def teardown(self) -> None:
        if self._torn_down:
            return
        self._torn_down = True
        is_main_thread = threading.current_thread() is threading.main_thread()
        prev_sigint = signal.signal(signal.SIGINT, signal.SIG_IGN) if is_main_thread else None
        try:
            print("[stack] Tearing down disposable local test stack...", flush=True)
            try:
                self.jwt_server.stop()
            except Exception as exc:
                print(
                    f"[stack] Warning: failed stopping JWT server: {exc}",
                    file=sys.stderr,
                    flush=True,
                )
            for cname in reversed(self.started_containers):
                try:
                    res = subprocess.run(
                        build_container_rm_cmd(self.runtime, cname),
                        capture_output=True,
                        text=True,
                        timeout=15.0,
                        check=False,
                    )
                    if res.returncode != 0:
                        detail = (res.stderr or res.stdout).strip()
                        print(
                            f"[stack] Warning: container removal for {cname} exited {res.returncode}: {detail}",
                            file=sys.stderr,
                            flush=True,
                        )
                except Exception as exc:
                    print(
                        f"[stack] Warning: failed removing container {cname}: {exc}",
                        file=sys.stderr,
                        flush=True,
                    )
            save_logs_dir = Path(getattr(self.args, "save_logs_dir", DEFAULT_SAVE_LOGS_DIR))
            saved_paths: List[Path] = []
            try:
                saved_paths = preserve_run_logs(self.layout, save_logs_dir)
            except Exception as exc:
                print(
                    f"[stack] Warning: failed preserving diagnostic logs to {save_logs_dir}: {exc}",
                    file=sys.stderr,
                    flush=True,
                )

            if not getattr(self.args, "keep_tmp", False):
                shutil.rmtree(self.layout["run_dir"], ignore_errors=True)
                print(f"[stack] Cleaned up {self.layout['run_dir']}", flush=True)
            else:
                print(
                    f"[stack] Keeping temp directory (--keep-temp): {self.layout['run_dir']}",
                    flush=True,
                )

            if saved_paths:
                print(f"[stack] Preserved diagnostic logs in {save_logs_dir}:", flush=True)
                for p in saved_paths:
                    print(f"[stack]   - {p}", flush=True)
            else:
                print(
                    f"[stack] Preserved log directory (no log files produced): {save_logs_dir}",
                    flush=True,
                )
        finally:
            if is_main_thread and prev_sigint is not None:
                signal.signal(signal.SIGINT, prev_sigint)


# ---------------------------------------------------------------------------
# Auto-Mode End-to-End Verification Checks
# ---------------------------------------------------------------------------


def _extract_joined_room_ids(sync_resp: Dict[str, Any]) -> set[str]:
    rooms = sync_resp.get("rooms")
    if not isinstance(rooms, dict):
        return set()
    joined = rooms.get("join")
    if not isinstance(joined, dict):
        return set()
    return set(joined.keys())


def build_sliding_sync_probe_body(room_range: Tuple[int, int] = (0, 20)) -> Dict[str, Any]:
    """Builds an MSC4186 Simplified Sliding Sync probe requesting typing & receipt extensions."""
    return {
        "lists": {"all": {"ranges": [[room_range[0], room_range[1]]]}},
        "extensions": {
            "typing": {"enabled": True},
            "receipts": {"enabled": True},
        },
    }


def extract_typing_user_ids(sync_payload: Dict[str, Any], room_id: str) -> List[str]:
    """Extracts currently typing MXIDs for `room_id` from v3 or MSC4186 Sliding Sync JSON."""
    if not isinstance(sync_payload, dict):
        return []
    # MSC4186 extensions.typing.rooms[room_id].typing_users / typing
    extensions = sync_payload.get("extensions")
    if isinstance(extensions, dict):
        typing_ext = extensions.get("typing")
        if isinstance(typing_ext, dict):
            typing_rooms = typing_ext.get("rooms")
            if isinstance(typing_rooms, dict) and isinstance(typing_rooms.get(room_id), dict):
                room_typing = typing_rooms[room_id]
                raw_users = room_typing.get("typing_users")
                if raw_users is None:
                    raw_users = room_typing.get("typing")
                if isinstance(raw_users, list):
                    return [str(u) for u in raw_users if isinstance(u, str)]

    # Matrix C-S /v3/sync rooms.join[room_id].ephemeral.events
    rooms = sync_payload.get("rooms")
    if isinstance(rooms, dict):
        joined = rooms.get("join")
        if isinstance(joined, dict) and isinstance(joined.get(room_id), dict):
            eph = joined[room_id].get("ephemeral")
            if isinstance(eph, dict):
                events = eph.get("events")
                if isinstance(events, list):
                    for ev in events:
                        if isinstance(ev, dict) and ev.get("type") == "m.typing":
                            content = ev.get("content")
                            if isinstance(content, dict) and isinstance(content.get("user_ids"), list):
                                return [str(u) for u in content["user_ids"] if isinstance(u, str)]
    return []


def extract_room_notification_count(sync_payload: Dict[str, Any], room_id: str) -> Optional[int]:
    """Extracts `notification_count` for `room_id` from v3 or Sliding Sync payloads."""
    if not isinstance(sync_payload, dict):
        return None
    rooms = sync_payload.get("rooms")
    if not isinstance(rooms, dict):
        return None
    if isinstance(rooms.get(room_id), dict) and "notification_count" in rooms[room_id]:
        val = rooms[room_id].get("notification_count")
        return int(val) if isinstance(val, (int, float)) else None
    joined = rooms.get("join")
    if isinstance(joined, dict) and isinstance(joined.get(room_id), dict):
        unread = joined[room_id].get("unread_notifications")
        if isinstance(unread, dict) and "notification_count" in unread:
            val = unread.get("notification_count")
            return int(val) if isinstance(val, (int, float)) else None
    return None


def build_msc4075_ring_content(
    call_id: str,
    notification_type: str = "ring",
    lifetime_ms: int = 60_000,
    sender_device_id: Optional[str] = None,
) -> Dict[str, Any]:
    """Constructs an `org.matrix.msc4075.rtc.notification` event content payload."""
    payload: Dict[str, Any] = {
        "call_id": call_id,
        "notification_type": notification_type,
        "lifetime": int(lifetime_ms),
    }
    if sender_device_id:
        payload["sender_device_id"] = sender_device_id
    return payload


def extract_msc4075_notifications(
    events: Sequence[Dict[str, Any]],
    now_ms: int,
    own_user_id: Optional[str] = None,
) -> List[Dict[str, Any]]:
    """Filters active (non-own, non-expired) MSC4075 / legacy call notify events."""
    active: List[Dict[str, Any]] = []
    for ev in events:
        if not isinstance(ev, dict):
            continue
        ev_type = ev.get("type")
        if ev_type not in (
            "org.matrix.msc4075.rtc.notification",
            "m.rtc.notification",
            "m.call.notify",
        ):
            continue
        sender = ev.get("sender")
        if own_user_id and sender == own_user_id:
            continue
        content = ev.get("content")
        if not isinstance(content, dict):
            continue
        orig_ts = ev.get("origin_server_ts")
        lifetime = content.get("lifetime", 60_000)
        if not isinstance(orig_ts, (int, float)) or not isinstance(lifetime, (int, float)):
            continue
        if int(orig_ts) + int(lifetime) <= now_ms:
            continue
        active.append(ev)
    return active


def build_msc4310_decline_content(notification_event_id: str) -> Dict[str, Any]:
    """Builds an MSC4310 `org.matrix.msc4310.rtc.decline` payload referencing `notification_event_id`."""
    return {
        "m.relates_to": {
            "rel_type": "m.reference",
            "event_id": notification_event_id,
        }
    }


def extract_msc4310_declines(
    events: Sequence[Dict[str, Any]],
    target_event_id: Optional[str] = None,
) -> List[Dict[str, Any]]:
    """Extracts valid MSC4310 (`org.matrix.msc4310.rtc.decline` / `m.rtc.decline`) events."""
    declines: List[Dict[str, Any]] = []
    for ev in events:
        if not isinstance(ev, dict):
            continue
        if ev.get("type") not in ("org.matrix.msc4310.rtc.decline", "m.rtc.decline"):
            continue
        content = ev.get("content")
        if not isinstance(content, dict):
            continue
        relates = content.get("m.relates_to")
        if not isinstance(relates, dict):
            continue
        if relates.get("rel_type") != "m.reference":
            continue
        ref_id = relates.get("event_id")
        if not isinstance(ref_id, str) or not ref_id.strip():
            continue
        if target_event_id is not None and ref_id != target_event_id:
            continue
        declines.append(ev)
    return declines


def parse_whoami_restore_response(
    status: int,
    body: Any,
    expected_user_id: str,
    expected_device_id: Optional[str] = None,
) -> bool:
    """Validates `/_matrix/client/v3/account/whoami` for authenticated restart restore."""
    if status != 200 or not isinstance(body, dict):
        return False
    if body.get("user_id") != expected_user_id:
        return False
    if expected_device_id and body.get("device_id") != expected_device_id:
        return False
    return True


def run_auto_checks(stack: LocalTestStack) -> int:
    """Execute unattended live API + isolated Ratrix binary audit checks."""
    checks: List[Tuple[str, bool, str]] = []

    def record(name: str, ok: bool, detail: str) -> None:
        checks.append((name, ok, detail))
        tag = "PASS" if ok else "FAIL"
        print(f"[auto] [{tag}] {name}: {detail}", flush=True)

    hs = stack.homeserver_url
    alice = stack.accounts["alice"]
    bob = stack.accounts["bob"]
    space_id = stack.rooms["space_id"]
    general_id = stack.rooms["general_room_id"]
    voice_id = stack.rooms["voice_room_id"]
    dm_id = stack.rooms["dm_room_id"]
    unencrypted_id = stack.rooms["unencrypted_room_id"]
    encrypted_id = stack.rooms["encrypted_room_id"]
    expected_rooms = {
        space_id,
        general_id,
        voice_id,
        dm_id,
        unencrypted_id,
        encrypted_id,
    }

    # 0. Verify .well-known/matrix/client (and /_matrix/client/v1/rtc/transports)
    try:
        wk_status, wk_body = http_json_request(f"{hs}/.well-known/matrix/client")
        foci = (
            (wk_body.get("org.matrix.msc4143.rtc_foci") or wk_body.get("m.rtc_foci"))
            if isinstance(wk_body, dict)
            else None
        )
        base_url = (
            (wk_body.get("m.homeserver") or {}).get("base_url")
            if isinstance(wk_body, dict)
            else None
        )
        has_jwt_focus = isinstance(foci, list) and any(
            isinstance(item, dict)
            and item.get("type") == "livekit"
            and str(item.get("livekit_service_url", "")).rstrip("/")
            == stack.jwt_service_url.rstrip("/")
            for item in foci
        )
        # Fallback check for MSC4143 /_matrix/client/v1/rtc/transports
        if not has_jwt_focus:
            rt_status, rt_body = http_json_request(
                f"{hs}/_matrix/client/v1/rtc/transports",
                access_token=alice["access_token"],
            )
            transports = (
                rt_body.get("transports")
                or rt_body.get("rtc_transports")
                or rt_body.get("foci")
                if isinstance(rt_body, dict)
                else None
            )
            has_jwt_focus = rt_status == 200 and isinstance(transports, list) and any(
                isinstance(item, dict)
                and item.get("type") == "livekit"
                and str(item.get("livekit_service_url", "")).rstrip("/")
                == stack.jwt_service_url.rstrip("/")
                for item in transports
            )
        record(
            "well_known_and_rtc_foci",
            wk_status == 200 and bool(base_url) and has_jwt_focus,
            f"status={wk_status}, base_url={base_url}, jwt_focus_discovered={has_jwt_focus}",
        )
    except Exception as exc:
        record("well_known_and_rtc_foci", False, f"{type(exc).__name__}: {exc}")

    # 1. Verify C-S Sync (and probe Simplified Sliding Sync) on @alice and @bob
    try:
        st_a, sync_a = http_json_request(
            f"{hs}/_matrix/client/v3/sync?timeout=0",
            access_token=alice["access_token"],
        )
        st_b, sync_b = http_json_request(
            f"{hs}/_matrix/client/v3/sync?timeout=0",
            access_token=bob["access_token"],
        )
        joined_a = _extract_joined_room_ids(sync_a) if isinstance(sync_a, dict) else set()
        joined_b = _extract_joined_room_ids(sync_b) if isinstance(sync_b, dict) else set()

        ss_status, _ = http_json_request(
            f"{hs}/_matrix/client/unstable/org.matrix.simplified_msc3575/sync",
            method="POST",
            body=build_sliding_sync_probe_body((0, 20)),
            access_token=alice["access_token"],
        )
        sync_ok = (
            st_a == 200
            and st_b == 200
            and expected_rooms.issubset(joined_a)
            and expected_rooms.issubset(joined_b)
        )
        record(
            "matrix_sync_alice_bob",
            sync_ok,
            (
                f"v3_sync=(alice:{st_a}/{len(joined_a)} rooms, bob:{st_b}/{len(joined_b)} rooms), "
                f"sliding_sync_status={ss_status}"
            ),
        )
    except Exception as exc:
        record("matrix_sync_alice_bob", False, f"{type(exc).__name__}: {exc}")

    # 2. Verify Space MSC1772 m.space.child reorder round-trip (move Voice above Text)
    try:
        matrix_put_state(
            hs,
            alice["access_token"],
            space_id,
            "m.space.child",
            voice_id,
            {"via": [stack.server_name], "order": "8", "suggested": True},
        )
        voice_state = matrix_get_state(
            hs, alice["access_token"], space_id, "m.space.child", voice_id
        )
        text_state = matrix_get_state(
            hs, alice["access_token"], space_id, "m.space.child", general_id
        )
        voice_order = str(voice_state.get("order", ""))
        text_order = str(text_state.get("order", ""))
        reorder_ok = bool(voice_order) and bool(text_order) and voice_order < text_order
        record(
            "space_msc1772_reorder",
            reorder_ok,
            f"voice_order={voice_order!r} < text_order={text_order!r}",
        )
    except Exception as exc:
        record("space_msc1772_reorder", False, f"{type(exc).__name__}: {exc}")

    # 3. Verify MSC3245 voice-note WAV upload & message round-trip between @alice and @bob
    try:
        wav_bytes, waveform = generate_synthetic_voice_note_wav(duration_ms=500)
        up_status, up_resp = http_json_request(
            f"{hs}/_matrix/media/v3/upload?filename=voice-note.wav",
            method="POST",
            raw_bytes=wav_bytes,
            content_type="audio/wav",
            access_token=alice["access_token"],
        )
        if up_status != 200 or not isinstance(up_resp, dict) or not up_resp.get("content_uri"):
            raise RuntimeError(f"WAV upload failed: HTTP {up_status} {up_resp}")
        mxc_uri = str(up_resp["content_uri"])
        vn_content = build_msc3245_voice_note_content(
            mxc_url=mxc_uri,
            filename="voice-note.wav",
            duration_ms=500,
            size_bytes=len(wav_bytes),
            waveform=waveform,
        )
        txn_id = f"vn-{secrets.token_hex(6)}"
        enc_room = urllib.parse.quote(general_id, safe="")
        send_status, send_resp = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_room}/send/m.room.message/{txn_id}",
            method="PUT",
            body=vn_content,
            access_token=alice["access_token"],
        )
        if send_status != 200 or not isinstance(send_resp, dict) or not send_resp.get("event_id"):
            raise RuntimeError(f"Voice note send failed: HTTP {send_status} {send_resp}")
        event_id = str(send_resp["event_id"])

        # Fetch as @bob:localhost and verify MSC3245 fields + media download round-trip
        msg_status, msg_resp = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_room}/messages?dir=b&limit=10",
            access_token=bob["access_token"],
        )
        chunk = msg_resp.get("chunk", []) if isinstance(msg_resp, dict) else []
        matched = next(
            (ev for ev in chunk if isinstance(ev, dict) and ev.get("event_id") == event_id),
            None,
        )
        ev_content = matched.get("content", {}) if isinstance(matched, dict) else {}
        msc3245_ok = (
            msg_status == 200
            and isinstance(ev_content, dict)
            and ev_content.get("msgtype") == "m.audio"
            and ev_content.get("org.matrix.msc3245.voice") == {}
            and (ev_content.get("org.matrix.msc1767.audio") or {}).get("duration") == 500
        )

        # Download media back as @bob (try authenticated v1 endpoint first, fallback to v3)
        parsed_mxc = urllib.parse.urlsplit(mxc_uri)
        mxc_server = parsed_mxc.netloc
        mxc_media_id = parsed_mxc.path.lstrip("/")
        dl_status, dl_body = http_json_request(
            f"{hs}/_matrix/client/v1/media/download/{mxc_server}/{mxc_media_id}",
            access_token=bob["access_token"],
        )
        if dl_status != 200 or not isinstance(dl_body, (bytes, bytearray)):
            dl_status, dl_body = http_json_request(
                f"{hs}/_matrix/media/v3/download/{mxc_server}/{mxc_media_id}",
                access_token=bob["access_token"],
            )
        bytes_match = dl_status == 200 and bytes(dl_body) == wav_bytes
        record(
            "msc3245_voice_note_roundtrip",
            msc3245_ok and bytes_match,
            f"event_id={event_id}, mxc={mxc_uri}, wav_bytes={len(wav_bytes)}, bob_download_match={bytes_match}",
        )
    except Exception as exc:
        record("msc3245_voice_note_roundtrip", False, f"{type(exc).__name__}: {exc}")

    # 4. Verify MatrixRTC OpenID -> POST /sfu/get JWT minting & LiveKit token claims
    try:
        enc_alice = urllib.parse.quote(alice["user_id"], safe="")
        oid_status, oid_resp = http_json_request(
            f"{hs}/_matrix/client/v3/user/{enc_alice}/openid/request_token",
            method="POST",
            body={},
            access_token=alice["access_token"],
        )
        if oid_status != 200 or not isinstance(oid_resp, dict):
            raise RuntimeError(f"OpenID request_token failed: HTTP {oid_status} {oid_resp}")

        expected_identity = f"{alice['user_id']}:{alice['device_id']}"
        sfu_req = {
            "room_id": voice_id,
            "slot_id": DEFAULT_MATRIX_RTC_SLOT_ID,
            "openid_token": oid_resp,
            "member": {
                "id": expected_identity,
                "claimed_user_id": alice["user_id"],
                "claimed_device_id": alice["device_id"],
            },
        }
        sfu_status, sfu_resp = http_json_request(
            f"{stack.jwt_service_url}/sfu/get",
            method="POST",
            body=sfu_req,
        )
        if sfu_status != 200 or not isinstance(sfu_resp, dict):
            raise RuntimeError(f"POST /sfu/get failed: HTTP {sfu_status} {sfu_resp}")

        claims = verify_livekit_jwt(str(sfu_resp["jwt"]), DEFAULT_LIVEKIT_SIGNING_KEY)
        video = claims.get("video") or {}
        claims_ok = (
            sfu_resp.get("url") == stack.livekit_url
            and claims.get("iss") == DEFAULT_LIVEKIT_ISSUER
            and claims.get("sub") == expected_identity
            and video.get("room") == voice_id
            and video.get("roomJoin") is True
            and video.get("canPublish") is True
            and video.get("canSubscribe") is True
            and video.get("canPublishData") is True
        )
        record(
            "matrixrtc_sfu_jwt_mint",
            claims_ok,
            f"url={sfu_resp.get('url')}, sub={claims.get('sub')}, room={video.get('room')}",
        )
    except Exception as exc:
        record("matrixrtc_sfu_jwt_mint", False, f"{type(exc).__name__}: {exc}")

    # 4a. Verify 30s m.typing TTL survives > 5s on Continuwuity (@alice -> @bob)
    try:
        enc_room = urllib.parse.quote(general_id, safe="")
        enc_alice_id = urllib.parse.quote(alice["user_id"], safe="")
        t_st, _ = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_room}/typing/{enc_alice_id}",
            method="PUT",
            body={"typing": True, "timeout": 30_000},
            access_token=alice["access_token"],
        )
        if t_st != 200:
            raise RuntimeError(f"PUT typing failed: HTTP {t_st}")
        time.sleep(5.5)
        b_st, b_sync = http_json_request(
            f"{hs}/_matrix/client/v3/sync?timeout=0",
            access_token=bob["access_token"],
        )
        typing_users = extract_typing_user_ids(b_sync if isinstance(b_sync, dict) else {}, general_id)
        http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_room}/typing/{enc_alice_id}",
            method="PUT",
            body={"typing": False},
            access_token=alice["access_token"],
        )
        record(
            "typing_30s_ttl_survives_5s",
            b_st == 200 and alice["user_id"] in typing_users,
            f"after_5_5s_typing_users={typing_users}",
        )
    except Exception as exc:
        record("typing_30s_ttl_survives_5s", False, f"{type(exc).__name__}: {exc}")

    # 4b. Verify own-message unread == 0 while peer unread increments and clears on m.read
    try:
        enc_room = urllib.parse.quote(general_id, safe="")
        # Drain/mark existing events read for @alice and @bob first via initial sync token.
        _, a_pre = http_json_request(f"{hs}/_matrix/client/v3/sync?timeout=0", access_token=alice["access_token"])
        _, b_pre = http_json_request(f"{hs}/_matrix/client/v3/sync?timeout=0", access_token=bob["access_token"])
        a_since = a_pre.get("next_batch") if isinstance(a_pre, dict) else None
        b_since = b_pre.get("next_batch") if isinstance(b_pre, dict) else None

        msg_txn = f"unread-{secrets.token_hex(6)}"
        m_st, m_resp = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_room}/send/m.room.message/{msg_txn}",
            method="PUT",
            body={"msgtype": "m.text", "body": "v0.3.1 unread check"},
            access_token=alice["access_token"],
        )
        if m_st != 200 or not isinstance(m_resp, dict) or not m_resp.get("event_id"):
            raise RuntimeError(f"Send text failed: HTTP {m_st} {m_resp}")
        ev_id = str(m_resp["event_id"])

        a_q = f"?timeout=0&since={urllib.parse.quote(a_since, safe='')}" if a_since else "?timeout=0"
        b_q = f"?timeout=0&since={urllib.parse.quote(b_since, safe='')}" if b_since else "?timeout=0"
        _, a_after = http_json_request(f"{hs}/_matrix/client/v3/sync{a_q}", access_token=alice["access_token"])
        _, b_after = http_json_request(f"{hs}/_matrix/client/v3/sync{b_q}", access_token=bob["access_token"])
        alice_unread = extract_room_notification_count(a_after if isinstance(a_after, dict) else {}, general_id) or 0
        bob_unread_before = extract_room_notification_count(b_after if isinstance(b_after, dict) else {}, general_id) or 0

        enc_ev = urllib.parse.quote(ev_id, safe="")
        rcpt_st, _ = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_room}/receipt/m.read/{enc_ev}",
            method="POST",
            body={},
            access_token=bob["access_token"],
        )
        _, b_cleared = http_json_request(f"{hs}/_matrix/client/v3/sync?timeout=0", access_token=bob["access_token"])
        bob_unread_after = extract_room_notification_count(b_cleared if isinstance(b_cleared, dict) else {}, general_id) or 0
        record(
            "own_vs_peer_unread_and_read_receipt",
            alice_unread == 0 and bob_unread_before >= 1 and rcpt_st == 200 and bob_unread_after == 0,
            f"alice_unread={alice_unread}, bob_before={bob_unread_before}, bob_after={bob_unread_after}",
        )
    except Exception as exc:
        record("own_vs_peer_unread_and_read_receipt", False, f"{type(exc).__name__}: {exc}")

    # 4c. Verify DM org.matrix.msc4075.rtc.notification delivery & expiry/leave clearing
    try:
        enc_dm = urllib.parse.quote(dm_id, safe="")
        ring_txn = f"ring-{secrets.token_hex(6)}"
        ring_body = build_msc4075_ring_content(
            call_id="",
            notification_type="ring",
            lifetime_ms=60_000,
            sender_device_id=alice["device_id"],
        )
        r_st, r_resp = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_dm}/send/org.matrix.msc4075.rtc.notification/{ring_txn}",
            method="PUT",
            body=ring_body,
            access_token=alice["access_token"],
        )
        if r_st != 200 or not isinstance(r_resp, dict) or not r_resp.get("event_id"):
            raise RuntimeError(f"Send MSC4075 ring failed: HTTP {r_st} {r_resp}")
        ring_ev_id = str(r_resp["event_id"])

        dm_st, dm_msgs = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_dm}/messages?dir=b&limit=10",
            access_token=bob["access_token"],
        )
        chunk = dm_msgs.get("chunk", []) if isinstance(dm_msgs, dict) else []
        now_ms = int(time.time() * 1000)
        active_rings = extract_msc4075_notifications(chunk, now_ms=now_ms, own_user_id=bob["user_id"])
        matched_ring = next((e for e in active_rings if e.get("event_id") == ring_ev_id), None)
        expired_rings = extract_msc4075_notifications(chunk, now_ms=now_ms + 120_000, own_user_id=bob["user_id"])

        decline_txn = f"decline-{secrets.token_hex(6)}"
        decline_body = build_msc4310_decline_content(ring_ev_id)
        d_st, d_resp = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_dm}/send/org.matrix.msc4310.rtc.decline/{decline_txn}",
            method="PUT",
            body=decline_body,
            access_token=bob["access_token"],
        )
        decline_ev_id = str(d_resp["event_id"]) if d_st == 200 and isinstance(d_resp, dict) and d_resp.get("event_id") else ""
        dm_after_st, dm_after_msgs = http_json_request(
            f"{hs}/_matrix/client/v3/rooms/{enc_dm}/messages?dir=b&limit=10",
            access_token=alice["access_token"],
        )
        after_chunk = dm_after_msgs.get("chunk", []) if isinstance(dm_after_msgs, dict) else []
        matched_declines = extract_msc4310_declines(after_chunk, target_event_id=ring_ev_id)
        record(
            "msc4075_dm_ring_and_clear",
            dm_st == 200
            and matched_ring is not None
            and all(e.get("event_id") != ring_ev_id for e in expired_rings)
            and d_st == 200
            and bool(decline_ev_id)
            and dm_after_st == 200
            and any(e.get("event_id") == decline_ev_id for e in matched_declines),
            f"ring_ev={ring_ev_id}, active_matched={matched_ring is not None}, expired_cleared={len(expired_rings)}, decline_ev={decline_ev_id}, decline_matched={len(matched_declines)}",
        )
    except Exception as exc:
        record("msc4075_dm_ring_and_clear", False, f"{type(exc).__name__}: {exc}")

    # 4d. Verify authenticated restart session restore via /whoami token+device validation
    try:
        who_st, who_body = http_json_request(
            f"{hs}/_matrix/client/v3/account/whoami",
            access_token=alice["access_token"],
        )
        restored_ok = parse_whoami_restore_response(
            who_st,
            who_body,
            expected_user_id=alice["user_id"],
            expected_device_id=alice.get("device_id"),
        )
        record(
            "authenticated_restart_session_restore",
            restored_ok,
            f"status={who_st}, user={who_body.get('user_id') if isinstance(who_body, dict) else None}",
        )
    except Exception as exc:
        record("authenticated_restart_session_restore", False, f"{type(exc).__name__}: {exc}")

    # 4e. Verify encrypted test room has m.room.encryption (m.megolm.v1.aes-sha2)
    try:
        enc_state = matrix_get_state(
            hs, alice["access_token"], encrypted_id, "m.room.encryption", ""
        )
        algo = enc_state.get("algorithm") if isinstance(enc_state, dict) else None
        record(
            "encrypted_room_megolm_state",
            algo == "m.megolm.v1.aes-sha2",
            f"room_id={encrypted_id}, algorithm={algo!r}",
        )
    except Exception as exc:
        record("encrypted_room_megolm_state", False, f"{type(exc).__name__}: {exc}")

    # 5. Isolated headless Ratrix cold-start + graceful-shutdown audit
    bin_path = Path(stack.args.bin)
    if not bin_path.exists():
        record(
            "ratrix_isolated_cold_start_audit",
            False,
            f"Ratrix binary not found at {bin_path} (build with `cargo build --release -p ratrix --locked` or pass --bin)",
        )
    else:
        warn_if_binary_stale(bin_path)
        audit_script = Path(__file__).resolve().parent / "ratrix_live_audit.py"
        audit_cmd = [
            sys.executable,
            str(audit_script),
            "--binary",
            str(bin_path),
            "--mode",
            "idle",
            "--idle-secs",
            str(stack.args.idle_secs),
            "--xdg-root",
            str(stack.layout["xdg_root"]),
            "--out-dir",
            str(stack.layout["audit_dir"]),
            "--local-stack",
        ]
        if stack.args.require_nvenc:
            audit_cmd.append("--require-nvenc")
        ab = ratrix_ab_overrides_for(stack)
        print(f"[auto] Running isolated Ratrix audit: {' '.join(audit_cmd)}", flush=True)
        audit_res = subprocess.run(
            wrap_ratrix_command(audit_cmd, ab),
            env=apply_ratrix_env_overlay(dict(os.environ), ab),
            check=False,
        )
        report_file = stack.layout["audit_dir"] / "report.json"
        audit_detail = f"exit={audit_res.returncode}"
        if report_file.exists():
            try:
                rep = json.loads(report_file.read_text(encoding="utf-8"))
                summ = rep.get("summary", {})
                audit_detail = (
                    f"exit={audit_res.returncode}, peak_rss={summ.get('peak_rss_mb')} MB, "
                    f"peak_fds={summ.get('peak_open_fds')}, "
                    f"pw_post_exit={summ.get('post_exit_pw_ratrix_nodes')}, "
                    f"encoders={rep.get('milestones', {}).get('encoders')}"
                )
            except Exception:
                pass
        record("ratrix_isolated_cold_start_audit", audit_res.returncode == 0, audit_detail)

    passed = sum(1 for _, ok, _ in checks if ok)
    total = len(checks)
    print("\n=== Ratrix Local Test Stack (--mode auto) Summary ===")
    for name, ok, detail in checks:
        print(f"[{'PASS' if ok else 'FAIL'}] {name:<34s} {detail}")
    print("-" * 72)
    print(f"OVERALL: {'PASS' if passed == total else 'FAIL'} ({passed}/{total} checks passed)")
    return 0 if passed == total else 1


# ---------------------------------------------------------------------------
# Interactive Mode Runner
# ---------------------------------------------------------------------------


# ---------------------------------------------------------------------------
# Ratrix process A/B overrides (P01 allocator / THP experiments, zero code edits)
# ---------------------------------------------------------------------------

_RATRIX_ENV_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*$")
# Keys that would break the isolation invariant (never touch the real ~/.config/ratrix).
PROTECTED_RATRIX_ENV_KEYS = frozenset(
    {
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "RATRIX_STORE_DIR",
        "RATRIX_CACHE_DIR",
    }
)
PR_SET_THP_DISABLE = 41
# prctl(PR_SET_THP_DISABLE) survives fork+execve, so the wrapped process (and only its subtree)
# runs with transparent huge pages disabled regardless of the system-wide THP mode.
THP_OFF_EXEC_SNIPPET = (
    "import ctypes, os, sys\n"
    "libc = ctypes.CDLL(None, use_errno=True)\n"
    f"if libc.prctl({PR_SET_THP_DISABLE}, 1, 0, 0, 0) != 0:\n"
    "    raise SystemExit('prctl(PR_SET_THP_DISABLE) failed: errno=%d' % ctypes.get_errno())\n"
    "os.execvp(sys.argv[1], sys.argv[1:])\n"
)


@dataclass(frozen=True)
class RatrixAbOverrides:
    """Environment overlay + argv wrapper applied only to the launched Ratrix (or audit) process."""

    env: Dict[str, str] = field(default_factory=dict)
    wrapper: Tuple[str, ...] = ()

    def is_empty(self) -> bool:
        return not self.env and not self.wrapper

    def describe(self) -> str:
        if self.is_empty():
            return "none (default)"
        parts = [f"{k}={v}" for k, v in sorted(self.env.items())]
        if self.wrapper:
            parts.append("THP disabled (prctl PR_SET_THP_DISABLE)")
        return ", ".join(parts)


def parse_ratrix_env_pairs(pairs: Sequence[str]) -> Dict[str, str]:
    """Parse repeatable --ratrix-env KEY=VAL values; reject malformed, duplicate or isolation keys."""
    out: Dict[str, str] = {}
    for raw in pairs:
        key, sep, value = raw.partition("=")
        if not sep or not _RATRIX_ENV_KEY_RE.match(key):
            raise ValueError(f"--ratrix-env expects KEY=VAL, got {raw!r}")
        if key in PROTECTED_RATRIX_ENV_KEYS:
            raise ValueError(f"--ratrix-env must not override isolation variable {key}")
        if key in out:
            raise ValueError(f"--ratrix-env sets {key} more than once")
        out[key] = value
    return out


def build_ratrix_ab_overrides(
    env_pairs: Sequence[str] = (),
    ld_preload: Optional[str] = None,
    thp_off: bool = False,
    path_exists: Callable[[str], bool] = os.path.exists,
    python_exe: str = sys.executable,
) -> RatrixAbOverrides:
    """Validate A/B flags into an env overlay and an optional THP-off exec wrapper."""
    env = parse_ratrix_env_pairs(env_pairs)
    if ld_preload is not None:
        if "LD_PRELOAD" in env:
            raise ValueError("use either --ratrix-ld-preload or --ratrix-env LD_PRELOAD=..., not both")
        if not os.path.isabs(ld_preload) or not path_exists(ld_preload):
            raise ValueError(f"--ratrix-ld-preload must be an existing absolute path, got {ld_preload!r}")
        env["LD_PRELOAD"] = ld_preload
    wrapper: Tuple[str, ...] = (python_exe, "-I", "-c", THP_OFF_EXEC_SNIPPET) if thp_off else ()
    return RatrixAbOverrides(env=env, wrapper=wrapper)


def apply_ratrix_env_overlay(base_env: Dict[str, str], overrides: RatrixAbOverrides) -> Dict[str, str]:
    """Return a copy of base_env with the overlay applied (LD_PRELOAD is prepended, not replaced)."""
    env = dict(base_env)
    for key, value in overrides.env.items():
        if key == "LD_PRELOAD" and env.get("LD_PRELOAD"):
            env[key] = f"{value}:{env['LD_PRELOAD']}"
        else:
            env[key] = value
    return env


def wrap_ratrix_command(cmd: Sequence[str], overrides: RatrixAbOverrides) -> List[str]:
    return [*overrides.wrapper, *cmd]


def ratrix_ab_overrides_for(stack: "LocalTestStack") -> RatrixAbOverrides:
    return getattr(stack.args, "ratrix_ab", None) or RatrixAbOverrides()


def _ensure_isolated_xdg_dirs(xdg_root: Path) -> None:
    for d in (
        xdg_root / "config",
        xdg_root / "data" / "ratrix" / "session",
        xdg_root / "cache" / "ratrix" / "public_media",
        xdg_root / "state" / "ratrix" / "logs",
    ):
        d.mkdir(parents=True, exist_ok=True)


def build_interactive_client_specs(
    args: argparse.Namespace,
    layout: Dict[str, Path],
    ab: RatrixAbOverrides,
    base_env: Optional[Dict[str, str]] = None,
) -> List[Dict[str, Any]]:
    """Build isolated launch specs for 1 (@alice) or 2 (@alice + @bob) Ratrix GUI clients."""
    clients = effective_client_count(args)
    alice_bin = Path(args.bin)
    alice_xdg = layout["xdg_root"]
    _ensure_isolated_xdg_dirs(alice_xdg)
    alice_env = apply_ratrix_env_overlay(build_isolated_xdg_env(alice_xdg, base_env=base_env), ab)
    specs: List[Dict[str, Any]] = [
        {
            "label": "alice",
            "bin_path": alice_bin,
            "cmd": wrap_ratrix_command([str(alice_bin)], ab),
            "xdg_root": alice_xdg,
            "store_dir": Path(alice_env["RATRIX_STORE_DIR"]),
            "stdout_log_path": layout["ratrix_stdout_log_path"],
            "env": alice_env,
        }
    ]
    if clients == 2:
        bob_bin_raw = getattr(args, "peer_bin", None) or args.bin
        bob_bin = Path(bob_bin_raw)
        bob_xdg = layout["run_dir"] / "xdg-bob"
        _ensure_isolated_xdg_dirs(bob_xdg)
        bob_env = apply_ratrix_env_overlay(build_isolated_xdg_env(bob_xdg, base_env=base_env), ab)
        if Path(bob_env["RATRIX_STORE_DIR"]).resolve() == Path(alice_env["RATRIX_STORE_DIR"]).resolve():
            raise ValueError(
                f"refusing dual-client launch: @bob store dir collides with @alice ({bob_env['RATRIX_STORE_DIR']})"
            )
        specs.append(
            {
                "label": "bob",
                "bin_path": bob_bin,
                "cmd": wrap_ratrix_command([str(bob_bin)], ab),
                "xdg_root": bob_xdg,
                "store_dir": Path(bob_env["RATRIX_STORE_DIR"]),
                "stdout_log_path": layout["run_dir"] / "ratrix-bob-stdout.log",
                "env": bob_env,
            }
        )
    return specs


def terminate_child_processes(
    children: Sequence[Tuple[str, Any]],
    *,
    sigint_timeout_s: float = 8.0,
    sigterm_timeout_s: float = 3.0,
) -> Dict[str, Optional[int]]:
    """Gracefully terminate child processes: SIGINT -> wait -> SIGTERM -> wait -> SIGKILL."""
    exit_codes: Dict[str, Optional[int]] = {}
    steps: Tuple[Tuple[str, float], ...] = (
        ("sigint", sigint_timeout_s),
        ("sigterm", sigterm_timeout_s),
        ("sigkill", 2.0),
    )
    active = [(label, proc) for label, proc in children if proc.poll() is None]
    for label, proc in children:
        if proc.poll() is not None:
            exit_codes[label] = proc.returncode
    for stage, timeout_s in steps:
        if not active:
            break
        for label, proc in active:
            if proc.poll() is not None:
                continue
            try:
                if stage == "sigint":
                    proc.send_signal(signal.SIGINT)
                elif stage == "sigterm":
                    proc.terminate()
                else:
                    proc.kill()
            except (ProcessLookupError, OSError):
                continue
        deadline = time.monotonic() + max(0.0, timeout_s)
        still_active: List[Tuple[str, Any]] = []
        for label, proc in active:
            remaining = max(0.0, deadline - time.monotonic())
            try:
                rc = proc.wait(timeout=remaining)
                exit_codes[label] = int(rc) if rc is not None else None
            except subprocess.TimeoutExpired:
                still_active.append((label, proc))
            except (ProcessLookupError, OSError):
                exit_codes[label] = proc.poll()
        active = still_active
    for label, proc in active:
        exit_codes[label] = proc.poll()
    return exit_codes


def print_interactive_banner(stack: LocalTestStack) -> None:
    alice = stack.accounts["alice"]
    bob = stack.accounts["bob"]
    rooms = stack.rooms
    clients = effective_client_count(stack.args)
    element_url = stack.element_web_url or "(disabled)"
    print("\n" + "=" * 78)
    if clients == 2:
        print("  RATRIX DISPOSABLE LOCAL TEST STACK — MANUAL DUAL-CLIENT QA")
    else:
        print("  RATRIX DISPOSABLE LOCAL TEST STACK — INTERACTIVE 2-CLIENT AUDIT")
    print("=" * 78)
    if stack.element_web_url:
        print(f"  Element Web URL (Browser) : {element_url}")
    elif clients == 1:
        print("  Element Web URL (Browser) : (disabled via --no-element-web)")
    print(f"  Ratrix Homeserver URL     : {stack.homeserver_url}")
    print(f"    Client 1 (@alice)       : username={alice['username']}  user_id={alice['user_id']}")
    print(f"    Password (@alice)       : {alice['password']}")
    if clients == 2:
        print(f"    Client 2 (@bob)         : username={bob['username']}  user_id={bob['user_id']}")
        print(f"    Password (@bob)         : {bob['password']}")
        print(f"    Isolated XDG (@bob)     : {stack.layout['run_dir'] / 'xdg-bob'}")
    else:
        print(f"    Browser Login (@bob)    : username={bob['username']}  user_id={bob['user_id']}")
        print(f"    Browser Password        : {bob['password']}")
    print("-" * 78)
    print(f"  LiveKit SFU               : {stack.livekit_url}  (JWT focus: {stack.jwt_service_url})")
    print(f"  Isolated XDG (@alice)     : {stack.layout['xdg_root']}")
    print(f"  Ratrix A/B Overrides      : {ratrix_ab_overrides_for(stack).describe()}")
    print(f"  Ratrix Diagnostic Log     : {stack.layout['diagnostic_log_path']}")
    print("-" * 78)
    print("  Dual MatrixRTC Test Rooms (both @alice and @bob joined):")
    print(f"    Encrypted Room (Megolm) : Ratrix Local Encrypted    ({rooms['encrypted_room_id']})")
    print(f"    Unencrypted Room        : Ratrix Local Unencrypted  ({rooms['unencrypted_room_id']})")
    print("  Additional Fixtures:")
    print(f"    Space                   : v030-audit-space          ({rooms['space_id']})")
    print(f"    Text Channel            : #general                  ({rooms['general_room_id']})")
    print(f"    Voice Channel           : lobby                     ({rooms['voice_room_id']})")
    print(f"    Direct Msg              : @bob:localhost            ({rooms['dm_room_id']})")
    print("-" * 78)
    if clients == 2:
        print("  Manual Dual-Client QA:")
        print(f"    1. Sign in Client 1 with Homeserver {stack.homeserver_url} as alice ({alice['user_id']}).")
        print(f"    2. Sign in Client 2 with Homeserver {stack.homeserver_url} as bob ({bob['user_id']}).")
        print("    3. Close both windows or press Ctrl+C anytime (no auto-timeout).")
    else:
        print("  Two-Client MatrixRTC QA Checklist:")
        print(f"    1. Open {element_url} in your browser and sign in as bob ({bob['user_id']}).")
        print(f"    2. Sign in on Ratrix with Homeserver {stack.homeserver_url} as alice ({alice['user_id']}).")
        print("    3. Test chat + voice/video call in 'Ratrix Local Unencrypted' first.")
        print("    4. Test E2EE verification + chat + voice/video call in 'Ratrix Local Encrypted'.")
        print(f"    5. Inspect live structured logs at {stack.layout['diagnostic_log_path']}.")
    print("=" * 78 + "\n", flush=True)


def run_interactive_mode(stack: LocalTestStack) -> int:
    print_interactive_banner(stack)
    ab = ratrix_ab_overrides_for(stack)
    try:
        specs = build_interactive_client_specs(stack.args, stack.layout, ab)
    except ValueError as exc:
        print(f"[stack] FAIL: {exc}", file=sys.stderr, flush=True)
        return 1

    for spec in specs:
        if not spec["bin_path"].exists():
            print(
                f"[stack] FAIL: Ratrix binary for @{spec['label']} not found at {spec['bin_path']}. "
                "Build with `cargo build --release -p ratrix --locked` or pass --binary / --peer-binary.",
                file=sys.stderr,
            )
            return 1
        warn_if_binary_stale(spec["bin_path"])

    use_prefix = len(specs) > 1
    if use_prefix:
        print(
            "[stack] Launching 2 isolated Ratrix GUI clients (@alice + @bob) "
            "(close both or press Ctrl+C to stop)...",
            flush=True,
        )
    else:
        print(
            "[stack] Launching Ratrix directly in manual QA mode "
            "(close Ratrix or press Ctrl+C to stop)...",
            flush=True,
        )

    stop_signal: List[int] = []

    def _on_stop_signal(signum: int, _frame: Any) -> None:
        if not stop_signal:
            stop_signal.append(signum)

    prev_sigint = signal.signal(signal.SIGINT, _on_stop_signal)
    prev_sigterm = signal.signal(signal.SIGTERM, _on_stop_signal)
    children: List[Tuple[str, subprocess.Popen[str]]] = []
    pump_threads: List[threading.Thread] = []
    stdout_lock = threading.Lock()

    def _pump_output(label: str, proc: subprocess.Popen[str], log_path: Path) -> None:
        prefix = f"[{label}] " if use_prefix else ""
        with log_path.open("w", encoding="utf-8", errors="replace") as log_fh:
            assert proc.stdout is not None
            for line in proc.stdout:
                log_fh.write(line)
                log_fh.flush()
                with stdout_lock:
                    sys.stdout.write(f"{prefix}{line}")
                    sys.stdout.flush()

    try:
        for spec in specs:
            label = spec["label"]
            log_path = spec["stdout_log_path"]
            print(f"[stack] Teeing @{label} stdout/stderr to {log_path}", flush=True)
            proc = subprocess.Popen(
                spec["cmd"],
                env=spec["env"],
                stdout=subprocess.PIPE,
                stderr=subprocess.STDOUT,
                text=True,
                bufsize=1,
            )
            children.append((label, proc))
            t = threading.Thread(
                target=_pump_output,
                args=(label, proc, log_path),
                name=f"ratrix-log-{label}",
                daemon=True,
            )
            t.start()
            pump_threads.append(t)

        while True:
            if stop_signal:
                sig = stop_signal[0]
                sig_name = "Ctrl+C" if sig == signal.SIGINT else f"signal {sig}"
                print(
                    f"\n[stack] {sig_name} received; stopping {len(children)} Ratrix client(s)...",
                    flush=True,
                )
                terminate_child_processes(children)
                return 0 if sig == signal.SIGINT else 128 + sig
            if all(proc.poll() is not None for _, proc in children):
                break
            time.sleep(0.1)

        if len(children) == 1:
            return int(children[0][1].wait())
        codes = [int(proc.wait()) for _, proc in children]
        return next((c for c in codes if c != 0), 0)
    finally:
        if any(proc.poll() is None for _, proc in children):
            terminate_child_processes(children)
        for t in pump_threads:
            t.join(timeout=1.0)
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)


def run_audit_mode(stack: LocalTestStack) -> int:
    print_interactive_banner(stack)
    bin_path = Path(stack.args.bin)
    if not bin_path.exists():
        print(
            f"[stack] FAIL: Ratrix binary not found at {bin_path}. "
            "Build with `cargo build --release -p ratrix --locked` or pass --binary.",
            file=sys.stderr,
        )
        return 1

    warn_if_binary_stale(bin_path)
    audit_script = Path(__file__).resolve().parent / "ratrix_live_audit.py"
    audit_cmd = [
        sys.executable,
        str(audit_script),
        "--binary",
        str(bin_path),
        "--mode",
        "interactive",
        "--xdg-root",
        str(stack.layout["xdg_root"]),
        "--out-dir",
        str(stack.layout["audit_dir"]),
        "--local-stack",
        "--check-post-share-rss",
        "--share-cycles",
        str(stack.args.share_cycles),
        "--max-wait-secs",
        str(stack.args.max_wait_secs),
    ]
    if stack.args.require_nvenc:
        audit_cmd.append("--require-nvenc")
    if stack.args.expect_screenshare_audio:
        audit_cmd.append("--expect-screenshare-audio")
    if stack.args.expect_voice_note:
        audit_cmd.append("--expect-voice-note")

    ab = ratrix_ab_overrides_for(stack)
    print(f"[stack] Launching interactive audit: {' '.join(audit_cmd)}", flush=True)
    res = subprocess.run(
        wrap_ratrix_command(audit_cmd, ab),
        env=apply_ratrix_env_overlay(dict(os.environ), ab),
        check=False,
    )
    return int(res.returncode)


# ---------------------------------------------------------------------------
# Offline Deterministic Self-Test (--self-test, zero containers required)
# ---------------------------------------------------------------------------


def run_self_test() -> int:
    """Deterministically verify JWTs, .well-known, CLI builders, HTTP /sfu/get, and XDG isolation."""
    results: List[Tuple[str, bool, str]] = []

    def check(name: str, cond: bool, detail: str) -> None:
        results.append((name, cond, detail))
        if not cond:
            print(f"[self-test] FAIL {name}: {detail}", file=sys.stderr)

    # 1. HS256 JWT minting, verification & tamper/expiry rejection
    now = 1_750_000_000
    test_signing_key = secrets.token_bytes(32)
    wrong_signing_key = secrets.token_bytes(32)
    while wrong_signing_key == test_signing_key:
        wrong_signing_key = secrets.token_bytes(32)
    encoded_jwt = mint_livekit_jwt(
        issuer="devkey",
        signing_key=test_signing_key,
        identity="@alice:localhost:DEV1",
        room="!lobby:localhost",
        ttl_secs=600,
        now=now,
    )
    claims = verify_livekit_jwt(encoded_jwt, test_signing_key, now=now + 10)
    video = claims.get("video", {})
    jwt_ok = (
        claims.get("iss") == "devkey"
        and claims.get("sub") == "@alice:localhost:DEV1"
        and video.get("room") == "!lobby:localhost"
        and video.get("roomJoin") is True
        and video.get("canPublish") is True
        and video.get("canSubscribe") is True
        and video.get("canPublishData") is True
    )
    check("jwt_mint_and_verify", jwt_ok, f"jwt_ok={jwt_ok}")

    wrong_secret_rejected = False
    try:
        verify_livekit_jwt(encoded_jwt, wrong_signing_key, now=now + 10)
    except ValueError:
        wrong_secret_rejected = True
    check("jwt_wrong_secret_rejected", wrong_secret_rejected, "wrong key raised ValueError")

    expired_rejected = False
    try:
        verify_livekit_jwt(encoded_jwt, test_signing_key, now=now + 601)
    except ValueError:
        expired_rejected = True
    check("jwt_expired_rejected", expired_rejected, "expired JWT raised ValueError")

    # 2. Built-in MatrixRtcJwtServer live HTTP round-trip on ephemeral loopback port
    def _mock_openid_resolver(openid: Dict[str, Any]) -> Optional[str]:
        if openid.get("access_token") == "bob_oid_tok":
            return "@bob:localhost"
        return None

    srv = MatrixRtcJwtServer(
        host="127.0.0.1",
        port=0,
        livekit_url="ws://127.0.0.1:7880",
        issuer="devkey",
        signing_key=test_signing_key,
        openid_user_resolver=_mock_openid_resolver,
    )
    srv.start()
    try:
        h_req = urllib.request.Request(f"{srv.base_url}/healthz", method="GET")
        with urllib.request.urlopen(h_req, timeout=3.0) as h_resp:
            h_status = int(h_resp.status)
            h_cors = h_resp.headers.get("Access-Control-Allow-Origin")
            h_body = json.loads(h_resp.read().decode("utf-8"))
        check(
            "jwt_server_healthz",
            h_status == 200
            and h_body.get("status") == "ok"
            and h_cors == "*",
            f"status={h_status}, cors={h_cors!r}, body={h_body}",
        )

        # OPTIONS CORS preflight
        opt_req = urllib.request.Request(f"{srv.base_url}/sfu/get", method="OPTIONS")
        with urllib.request.urlopen(opt_req, timeout=3.0) as opt_resp:
            allow_origin = opt_resp.headers.get("Access-Control-Allow-Origin")
            allow_methods = opt_resp.headers.get("Access-Control-Allow-Methods") or ""
            allow_headers = opt_resp.headers.get("Access-Control-Allow-Headers") or ""
            cors_ok = (
                opt_resp.status == 204
                and allow_origin == "*"
                and "GET" in allow_methods
                and "POST" in allow_methods
                and "OPTIONS" in allow_methods
                and "Content-Type" in allow_headers
                and "Authorization" in allow_headers
            )
        check(
            "jwt_server_options_cors",
            cors_ok,
            f"origin={allow_origin!r}, methods={allow_methods!r}, headers={allow_headers!r}",
        )

        # MSC4195 POST /sfu/get (verify CORS header on 200 response)
        sfu_ok_req = urllib.request.Request(
            f"{srv.base_url}/sfu/get",
            data=json.dumps(
                {
                    "room_id": "!voice:localhost",
                    "slot_id": DEFAULT_MATRIX_RTC_SLOT_ID,
                    "openid_token": {
                        "access_token": "oid_tok_123",
                        "token_type": "Bearer",
                        "matrix_server_name": "localhost",
                        "expires_in": 3600,
                    },
                    "member": {
                        "id": "@alice:localhost:DEV1",
                        "claimed_user_id": "@alice:localhost",
                        "claimed_device_id": "DEV1",
                    },
                }
            ).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        with urllib.request.urlopen(sfu_ok_req, timeout=3.0) as sfu_ok_resp:
            s1 = int(sfu_ok_resp.status)
            s1_cors = sfu_ok_resp.headers.get("Access-Control-Allow-Origin")
            r1 = json.loads(sfu_ok_resp.read().decode("utf-8"))
        c1 = verify_livekit_jwt(r1["jwt"], test_signing_key) if s1 == 200 else {}
        check(
            "jwt_server_sfu_get_msc4195",
            s1 == 200
            and s1_cors == "*"
            and r1.get("url") == "ws://127.0.0.1:7880"
            and c1.get("sub") == "@alice:localhost:DEV1"
            and (c1.get("video") or {}).get("room") == "!voice:localhost",
            f"status={s1}, cors={s1_cors!r}",
        )

        # Legacy POST /sfu/get
        s2, r2 = http_json_request(
            f"{srv.base_url}/sfu/get",
            method="POST",
            body={
                "room": "!legacy:localhost",
                "device_id": "DEV2",
                "openid_token": {
                    "access_token": "oid_tok_456",
                    "token_type": "Bearer",
                    "matrix_server_name": "localhost",
                    "expires_in": 3600,
                },
                "member": {
                    "id": "@bob:localhost:DEV2",
                    "claimed_user_id": "@bob:localhost",
                    "claimed_device_id": "DEV2",
                },
            },
        )
        c2 = verify_livekit_jwt(r2["jwt"], test_signing_key) if s2 == 200 else {}
        check(
            "jwt_server_sfu_get_legacy",
            s2 == 200
            and c2.get("sub") == "@bob:localhost:DEV2"
            and (c2.get("video") or {}).get("room") == "!legacy:localhost",
            f"status={s2}, sub={c2.get('sub')!r}",
        )

        # Element Web MSC4195 POST /sfu/get with device-only member.id + claimed_user_id
        s_ew1, r_ew1 = http_json_request(
            f"{srv.base_url}/sfu/get",
            method="POST",
            body={
                "room_id": "!voice:localhost",
                "slot_id": DEFAULT_MATRIX_RTC_SLOT_ID,
                "openid_token": {
                    "access_token": "bob_oid_tok",
                    "token_type": "Bearer",
                    "matrix_server_name": "localhost",
                    "expires_in": 3600,
                },
                "member": {
                    "id": "Vpc7BTxV84",
                    "claimed_user_id": "@bob:localhost",
                    "claimed_device_id": "Vpc7BTxV84",
                },
            },
        )
        c_ew1 = verify_livekit_jwt(r_ew1["jwt"], test_signing_key) if s_ew1 == 200 else {}
        check(
            "jwt_server_sfu_get_element_web_msc4195_sub",
            s_ew1 == 200 and c_ew1.get("sub") == "@bob:localhost:Vpc7BTxV84",
            f"status={s_ew1}, sub={c_ew1.get('sub')!r}",
        )

        # Element Web legacy POST /sfu/get (room + device_id + openid_token only, no member block)
        s_ew2, r_ew2 = http_json_request(
            f"{srv.base_url}/sfu/get",
            method="POST",
            body={
                "room": "!voice:localhost",
                "device_id": "Vpc7BTxV84",
                "openid_token": {
                    "access_token": "bob_oid_tok",
                    "token_type": "Bearer",
                    "matrix_server_name": "localhost",
                    "expires_in": 3600,
                },
            },
        )
        c_ew2 = verify_livekit_jwt(r_ew2["jwt"], test_signing_key) if s_ew2 == 200 else {}
        check(
            "jwt_server_sfu_get_element_web_openid_sub",
            s_ew2 == 200 and c_ew2.get("sub") == "@bob:localhost:Vpc7BTxV84",
            f"status={s_ew2}, sub={c_ew2.get('sub')!r}",
        )

        # Bad payload rejected cleanly with CORS header on 400 error response
        bad_req = urllib.request.Request(
            f"{srv.base_url}/sfu/get",
            data=json.dumps({"room_id": "!missing-openid:localhost"}).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        s3 = 0
        s3_cors = None
        r3: Any = None
        try:
            urllib.request.urlopen(bad_req, timeout=3.0)
        except urllib.error.HTTPError as err:
            s3 = int(err.code)
            s3_cors = err.headers.get("Access-Control-Allow-Origin")
            r3 = json.loads(err.read().decode("utf-8"))
        check(
            "jwt_server_bad_request_rejected",
            s3 == 400
            and s3_cors == "*"
            and isinstance(r3, dict)
            and r3.get("errcode") == "M_BAD_JSON",
            f"status={s3}, cors={s3_cors!r}, body={r3}",
        )
    finally:
        srv.stop()

    # 3. .well-known JSON & CONTINUWUITY_WELL_KNOWN Figment env generation
    wk = build_well_known_client_json("http://127.0.0.1:8008", "http://127.0.0.1:8088")
    wk_ok = (
        wk["m.homeserver"]["base_url"] == "http://127.0.0.1:8008"
        and wk["org.matrix.msc4143.rtc_foci"]
        == [{"type": "livekit", "livekit_service_url": "http://127.0.0.1:8088"}]
    )
    check("well_known_client_json", wk_ok, json.dumps(wk))

    wk_env = build_continuwuity_well_known_env(
        "http://127.0.0.1:8008", "http://127.0.0.1:8088"
    )
    wk_env_ok = (
        'client="http://127.0.0.1:8008"' in wk_env
        and 'rtc_foci=[' in wk_env
        and 'livekit_service_url="http://127.0.0.1:8088"' in wk_env
        and 'type="livekit"' in wk_env
    )
    check("continuwuity_well_known_env", wk_env_ok, wk_env)

    # 4. Container runtime auto-detection & CLI builders for kiri, docker, podman
    rt_pref_kiri = detect_container_runtime(
        None, which_fn=lambda name: f"/usr/bin/{name}" if name in ("kiri", "docker") else None
    )
    rt_fallback_docker = detect_container_runtime(
        None, which_fn=lambda name: "/usr/bin/docker" if name == "docker" else None
    )
    rt_override_podman = detect_container_runtime(
        "podman", which_fn=lambda name: "/usr/bin/podman" if name == "podman" else None
    )
    check(
        "runtime_auto_detection",
        rt_pref_kiri == "kiri"
        and rt_fallback_docker == "docker"
        and rt_override_podman == "podman",
        f"pref={rt_pref_kiri}, fallback={rt_fallback_docker}, override={rt_override_podman}",
    )

    for rt in SUPPORTED_RUNTIMES:
        hs_cmd = build_continuwuity_run_cmd(
            runtime=rt,
            container_name=f"ratrix-test-continuwuity-{rt}",
            image=DEFAULT_CONTINUWUITY_IMAGE,
            host="127.0.0.1",
            port=8008,
            db_dir=Path("/tmp/fake-db"),
            server_name="localhost",
            registration_token="ephemeral-tok",
            well_known_env=wk_env,
            jwt_service_url="http://127.0.0.1:8088",
            use_host_network=True,
        )
        lk_cmd = build_livekit_run_cmd(
            runtime=rt,
            container_name=f"ratrix-test-livekit-{rt}",
            image=DEFAULT_LIVEKIT_IMAGE,
            host="127.0.0.1",
            port=7880,
            use_host_network=True,
        )
        rm_cmd = build_container_rm_cmd(rt, f"ratrix-test-continuwuity-{rt}")
        ew_cmd = build_element_web_run_cmd(
            runtime=rt,
            container_name=f"ratrix-test-element-web-{rt}",
            image=DEFAULT_ELEMENT_IMAGE,
            host="127.0.0.1",
            port=8080,
            config_path=Path("/tmp/fake-element-config.json"),
        )
        cli_ok = (
            hs_cmd[0] == rt
            and "--network" in hs_cmd
            and "host" in hs_cmd
            and "CONTINUWUITY_REGISTRATION_TOKEN=ephemeral-tok" in hs_cmd
            and any(arg.startswith("CONTINUWUITY_MATRIX_RTC__FOCI=") for arg in hs_cmd)
            and lk_cmd[0] == rt
            and "--dev" in lk_cmd
            and "--bind" in lk_cmd
            and rm_cmd == [rt, "rm", "-f", f"ratrix-test-continuwuity-{rt}"]
            and ew_cmd[0] == rt
            and "--network" not in ew_cmd
            and "127.0.0.1:8080:80" in ew_cmd
            and any(arg.endswith(":/app/config.json:ro") for arg in ew_cmd)
            and ew_cmd[-1] == DEFAULT_ELEMENT_IMAGE
        )
        check(f"container_cli_{rt}", cli_ok, f"hs_args={len(hs_cmd)}, lk_args={len(lk_cmd)}, ew_args={len(ew_cmd)}")

    # 4b. Element Web config.json & mode flags
    ew_cfg = build_element_web_config(
        "http://127.0.0.1:8008",
        "localhost",
        "http://127.0.0.1:8088",
        "ws://127.0.0.1:7880",
    )
    ew_cfg_text = json.dumps(ew_cfg).lower()
    ew_cfg_ok = (
        ew_cfg["default_server_config"]["m.homeserver"]["base_url"] == "http://127.0.0.1:8008"
        and ew_cfg["default_server_config"]["m.homeserver"]["server_name"] == "localhost"
        and ew_cfg["show_labs_settings"] is True
        and ew_cfg["disable_guests"] is True
        and ew_cfg["disable_3pid_login"] is True
        and ew_cfg["element_call"]["livekit_service_url"] == "http://127.0.0.1:8088"
        and ew_cfg["element_call"]["livekit_url"] == "ws://127.0.0.1:7880"
        and "matrix.org" not in ew_cfg_text
        and "vector.im" not in ew_cfg_text
        and "element.io" not in ew_cfg_text
    )
    check("element_web_config_json", ew_cfg_ok, "local homeserver + Element Call, zero external defaults")

    ew_mode_ok = (
        should_start_element_web(parse_args(["--mode", "interactive"])) is True
        and should_start_element_web(parse_args(["--mode", "interactive", "--no-element-web"])) is False
        and should_start_element_web(parse_args(["--mode", "auto"])) is False
        and should_start_element_web(parse_args(["--mode", "auto", "--with-element-web"])) is True
    )
    check("element_web_mode_flags", ew_mode_ok, "interactive default on, --no-element-web / --with-element-web")

    # 5. Isolated XDG layout, env guardrails, manifest, and synthetic WAV
    layout = create_isolated_run_layout()
    try:
        iso_env = build_isolated_xdg_env(layout["xdg_root"], base_env={})
        real_home = Path.home().resolve()
        xdg_ok = (
            str(layout["run_dir"]).startswith("/tmp/ratrix-local-test-")
            and iso_env["XDG_CONFIG_HOME"].startswith(str(layout["xdg_root"]))
            and iso_env["XDG_DATA_HOME"].startswith(str(layout["xdg_root"]))
            and iso_env["XDG_CACHE_HOME"].startswith(str(layout["xdg_root"]))
            and iso_env["XDG_STATE_HOME"].startswith(str(layout["xdg_root"]))
            and layout["diagnostic_log_path"] == layout["xdg_state"] / "ratrix" / "logs" / "ratrix-session.log"
            and iso_env["RATRIX_STORE_DIR"].startswith(str(layout["xdg_root"]))
            and not iso_env["XDG_CONFIG_HOME"].startswith(str(real_home / ".config" / "ratrix"))
            and not iso_env["XDG_DATA_HOME"].startswith(str(real_home / ".local" / "share" / "ratrix"))
            and not iso_env["XDG_STATE_HOME"].startswith(str(real_home / ".local" / "state" / "ratrix"))
        )
        check("xdg_isolation_layout", xdg_ok, f"xdg_root={layout['xdg_root']}")

        # Guardrail must reject real ~/.config/ratrix and ~/.local/state/ratrix
        guard_rejected = False
        try:
            build_isolated_xdg_env(real_home / ".config" / "ratrix", base_env={})
        except ValueError:
            guard_rejected = True
        check("xdg_guardrail_rejects_real_profile", guard_rejected, "rejected ~/.config/ratrix")

        guard_state_rejected = False
        try:
            build_isolated_xdg_env(real_home / ".local" / "state" / "ratrix", base_env={})
        except ValueError:
            guard_state_rejected = True
        check("xdg_guardrail_rejects_real_state", guard_state_rejected, "rejected ~/.local/state/ratrix")

        manifest = build_stack_manifest(
            runtime="kiri",
            run_dir=layout["run_dir"],
            xdg_root=layout["xdg_root"],
            homeserver_url="http://127.0.0.1:8008",
            server_name="localhost",
            livekit_url="ws://127.0.0.1:7880",
            jwt_service_url="http://127.0.0.1:8088",
            registration_token="tok",
            containers=["ratrix-test-continuwuity-1", "ratrix-test-livekit-1"],
            accounts={"alice": {"user_id": "@alice:localhost"}},
            rooms={"space_id": "!space:localhost", "voice_room_id": "!voice:localhost"},
            element_web_url="http://127.0.0.1:8080",
            diagnostic_log_path=layout["diagnostic_log_path"],
        )
        layout["manifest_path"].write_text(json.dumps(manifest), encoding="utf-8")
        loaded = json.loads(layout["manifest_path"].read_text(encoding="utf-8"))
        check(
            "manifest_roundtrip",
            loaded["homeserver_url"] == "http://127.0.0.1:8008"
            and loaded["element_web_url"] == "http://127.0.0.1:8080"
            and loaded["diagnostic_log_path"] == str(layout["diagnostic_log_path"])
            and loaded["well_known_client"]["org.matrix.msc4143.rtc_foci"][0]["type"] == "livekit",
            f"keys={sorted(loaded.keys())}",
        )
    finally:
        shutil.rmtree(layout["run_dir"], ignore_errors=True)

    # 5b. Dual unencrypted & encrypted MatrixRTC room payload builders
    unenc_payload = build_unencrypted_test_room_payload(["@bob:localhost"])
    enc_payload = build_encrypted_test_room_payload(["@bob:localhost"])
    unenc_events = (unenc_payload.get("power_level_content_override") or {}).get("events") or {}
    enc_events = (enc_payload.get("power_level_content_override") or {}).get("events") or {}
    enc_init = enc_payload.get("initial_state") or []
    rooms_ok = (
        unenc_payload.get("invite") == ["@bob:localhost"]
        and "initial_state" not in unenc_payload
        and unenc_events.get("m.call.member") == 0
        and unenc_events.get("org.matrix.msc3401.call.member") == 0
        and enc_payload.get("invite") == ["@bob:localhost"]
        and enc_events.get("m.call.member") == 0
        and enc_events.get("org.matrix.msc3401.call.member") == 0
        and enc_init
        == [
            {
                "type": "m.room.encryption",
                "state_key": "",
                "content": {"algorithm": "m.megolm.v1.aes-sha2"},
            }
        ]
    )
    check("dual_room_provisioning_payloads", rooms_ok, "unencrypted + encrypted Megolm payloads with MatrixRTC PL=0")

    wav_bytes, waveform = generate_synthetic_voice_note_wav(duration_ms=500)
    vn_payload = build_msc3245_voice_note_content(
        mxc_url="mxc://localhost/test123",
        filename="voice-note.wav",
        duration_ms=500,
        size_bytes=len(wav_bytes),
        waveform=waveform,
    )
    wav_ok = (
        wav_bytes[:4] == b"RIFF"
        and wav_bytes[8:12] == b"WAVE"
        and vn_payload["msgtype"] == "m.audio"
        and vn_payload["org.matrix.msc3245.voice"] == {}
        and vn_payload["org.matrix.msc1767.audio"]["duration"] == 500
    )
    check("synthetic_wav_and_msc3245_payload", wav_ok, f"wav_bytes={len(wav_bytes)}")

    # 6. Continuwuity first-admin bootstrap token extraction regression test
    sample_cw_log = (
        "\n\x1b[1m============\x1b[0m\n"
        "Welcome to \x1b[1;95mContinuwuity\x1b[0m \x1b[1m26.11.1 (689e7a8)\x1b[0m!\n\n"
        "In order to use your new homeserver, you need to create its first user account.\n"
        "Open your Matrix client of choice and register an account on \x1b[1;32mlocalhost\x1b[0m "
        "using the registration token \x1b[1;32mSampleBootTok99AZ\x1b[0m . "
        "Pick your own username and password!\n"
        "\x1b[31mThe registration token you set in your configuration will not function\x1b[0m "
        "until you create an account using the token above.\n"
    )
    extracted_tok = extract_continuwuity_bootstrap_token(sample_cw_log)
    check(
        "continuwuity_bootstrap_token_extraction",
        extracted_tok == "SampleBootTok99AZ",
        "bootstrap token extracted",
    )

    # 7. v0.3.1 Sliding Sync probe, typing/unread/MSC4075/whoami helpers
    probe = build_sliding_sync_probe_body((0, 25))
    check(
        "sliding_sync_probe_extensions",
        probe["extensions"]["typing"]["enabled"] is True
        and probe["extensions"]["receipts"]["enabled"] is True
        and probe["lists"]["all"]["ranges"] == [[0, 25]],
        json.dumps(probe),
    )
    typing_v3 = {
        "rooms": {
            "join": {
                "!g:localhost": {
                    "ephemeral": {
                        "events": [
                            {"type": "m.typing", "content": {"user_ids": ["@alice:localhost"]}}
                        ]
                    },
                    "unread_notifications": {"notification_count": 3},
                }
            }
        }
    }
    typing_ss = {
        "extensions": {"typing": {"rooms": {"!g:localhost": {"typing": ["@bob:localhost"]}}}},
        "rooms": {"!g:localhost": {"notification_count": 0}},
    }
    check(
        "typing_and_unread_extractors",
        extract_typing_user_ids(typing_v3, "!g:localhost") == ["@alice:localhost"]
        and extract_typing_user_ids(typing_ss, "!g:localhost") == ["@bob:localhost"]
        and extract_room_notification_count(typing_v3, "!g:localhost") == 3
        and extract_room_notification_count(typing_ss, "!g:localhost") == 0,
        "v3 + sliding sync typing/unread extractors",
    )
    ring_c = build_msc4075_ring_content("", "ring", 60_000, "DEV_A")
    sample_evs = [
        {
            "type": "org.matrix.msc4075.rtc.notification",
            "event_id": "$r1",
            "sender": "@alice:localhost",
            "origin_server_ts": 100_000,
            "content": ring_c,
        },
        {
            "type": "org.matrix.msc4075.rtc.notification",
            "event_id": "$own",
            "sender": "@bob:localhost",
            "origin_server_ts": 100_000,
            "content": ring_c,
        },
    ]
    check(
        "msc4075_notification_filter_and_expiry",
        len(extract_msc4075_notifications(sample_evs, 120_000, own_user_id="@bob:localhost")) == 1
        and len(extract_msc4075_notifications(sample_evs, 170_000, own_user_id="@bob:localhost")) == 0,
        "filters own sender and expires at origin_server_ts + lifetime",
    )
    decline_c = build_msc4310_decline_content("$r1")
    decline_evs = [
        {
            "type": "org.matrix.msc4310.rtc.decline",
            "event_id": "$d1",
            "sender": "@bob:localhost",
            "origin_server_ts": 105_000,
            "content": decline_c,
        },
        {
            "type": "m.rtc.decline",
            "event_id": "$d2",
            "sender": "@bob:localhost",
            "origin_server_ts": 106_000,
            "content": {"m.relates_to": {"rel_type": "m.reference", "event_id": "$other"}},
        },
        {
            "type": "org.matrix.msc4310.rtc.decline",
            "event_id": "$d_bad",
            "sender": "@bob:localhost",
            "origin_server_ts": 107_000,
            "content": {"m.relates_to": {"rel_type": "m.replace", "event_id": "$r1"}},
        },
    ]
    check(
        "msc4310_decline_relation_formatting",
        decline_c == {"m.relates_to": {"rel_type": "m.reference", "event_id": "$r1"}}
        and len(extract_msc4310_declines(decline_evs, target_event_id="$r1")) == 1
        and len(extract_msc4310_declines(decline_evs)) == 2,
        "validates MSC4310 m.reference relation payload and extractor",
    )
    check(
        "whoami_restore_parser",
        parse_whoami_restore_response(
            200,
            {"user_id": "@alice:localhost", "device_id": "DEV1"},
            "@alice:localhost",
            "DEV1",
        )
        and not parse_whoami_restore_response(
            200,
            {"user_id": "@alice:localhost", "device_id": "WRONG"},
            "@alice:localhost",
            "DEV1",
        ),
        "validates status, user_id, and device_id",
    )

    # 28. Pre-flight port-in-use detection
    busy_sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    busy_port = 0
    port_err_msg = ""
    port_cleared = False
    try:
        busy_sock.bind(("127.0.0.1", 0))
        busy_sock.listen(1)
        busy_port = busy_sock.getsockname()[1]
        try:
            check_ports_available(
                "127.0.0.1",
                [("Element Web", busy_port, "--element-port")],
            )
        except RuntimeError as exc:
            port_err_msg = str(exc)
    finally:
        busy_sock.close()
    if busy_port:
        check_ports_available(
            "127.0.0.1",
            [("Element Web", busy_port, "--element-port")],
        )
        port_cleared = True
    check(
        "preflight_port_in_use_detection",
        bool(port_err_msg)
        and str(busy_port) in port_err_msg
        and "--element-port" in port_err_msg
        and port_cleared,
        f"detected occupied port {busy_port} and named --element-port",
    )

    # 29. Stale ratrix-test-* container discovery & cleanup command construction
    stale_ps_cmd = build_container_ps_stale_cmd("docker")
    stale_cmds_seen: List[List[str]] = []

    def _fake_stale_run(cmd: Sequence[str], **_kwargs: Any) -> Any:
        cmd_list = list(cmd)
        stale_cmds_seen.append(cmd_list)
        if cmd_list[:3] == ["docker", "ps", "-aq"]:
            return subprocess.CompletedProcess(
                cmd_list, 0, stdout="cid-stale-1\ncid-stale-2\n", stderr=""
            )
        if "--format" in cmd_list:
            return subprocess.CompletedProcess(
                cmd_list,
                0,
                stdout="cid-stale-1\tratrix-test-continuwuity-1\ncid-stale-2\tratrix-test-livekit-1\n",
                stderr="",
            )
        return subprocess.CompletedProcess(cmd_list, 0, stdout="", stderr="")

    removed_stale = cleanup_stale_containers("docker", run_fn=_fake_stale_run)
    check(
        "stale_container_discovery_and_cleanup_cmds",
        stale_ps_cmd == ["docker", "ps", "-aq", "--filter", "name=ratrix-test-"]
        and removed_stale == ["cid-stale-1", "cid-stale-2"]
        and ["docker", "rm", "-f", "cid-stale-1"] in stale_cmds_seen
        and ["docker", "rm", "-f", "cid-stale-2"] in stale_cmds_seen,
        f"stale ps cmd={stale_ps_cmd}, removed={removed_stale}",
    )

    # 30. Teardown resilience (independent rm -f per container + SIGINT shielding)
    from unittest import mock

    teardown_cmds: List[List[str]] = []
    sigint_handlers_during_rm: List[Any] = []
    prev_sigint_before_test = signal.getsignal(signal.SIGINT)

    def _fake_teardown_run(cmd: Sequence[str], **_kwargs: Any) -> Any:
        cmd_list = list(cmd)
        teardown_cmds.append(cmd_list)
        sigint_handlers_during_rm.append(signal.getsignal(signal.SIGINT))
        if cmd_list[-1] == "ratrix-test-c2":
            raise RuntimeError("simulated rm failure on c2")
        return subprocess.CompletedProcess(cmd_list, 0, stdout="", stderr="")

    td_save_dir = Path(tempfile.mkdtemp(prefix="ratrix-selftest-save-", dir="/tmp"))
    try:
        with mock.patch("shutil.which", return_value="/usr/bin/docker"):
            td_args = parse_args(
                ["--mode", "auto", "--runtime", "docker", "--save-logs-dir", str(td_save_dir)]
            )
            td_stack = LocalTestStack(td_args)
        td_stack.started_containers = [
            "ratrix-test-c1",
            "ratrix-test-c2",
            "ratrix-test-c3",
        ]
        run_dir_existed_before = td_stack.layout["run_dir"].exists()
        with mock.patch.object(subprocess, "run", side_effect=_fake_teardown_run):
            td_stack.teardown()
            # Second call must be a single-pass no-op.
            td_stack.teardown()
    finally:
        shutil.rmtree(td_save_dir, ignore_errors=True)
    sigint_restored = signal.getsignal(signal.SIGINT) is prev_sigint_before_test
    check(
        "teardown_resilience_and_sigint_shield",
        run_dir_existed_before
        and not td_stack.layout["run_dir"].exists()
        and teardown_cmds
        == [
            ["docker", "rm", "-f", "ratrix-test-c3"],
            ["docker", "rm", "-f", "ratrix-test-c2"],
            ["docker", "rm", "-f", "ratrix-test-c1"],
        ]
        and len(sigint_handlers_during_rm) == 3
        and all(h is signal.SIG_IGN for h in sigint_handlers_during_rm)
        and sigint_restored,
        "all 3 containers removed despite c2 error, SIGINT shielded & restored, single-pass",
    )

    # 31. Container-alive guard fails fast when container exits prematurely
    t0 = time.monotonic()
    tcp_ok, tcp_detail = wait_for_tcp_port(
        "127.0.0.1",
        9,
        timeout_s=10.0,
        interval_s=0.2,
        is_alive_fn=lambda: (False, "container 'ratrix-test-dead' is not running"),
    )
    http_ok, http_detail = wait_for_http_ok(
        "http://127.0.0.1:9/healthz",
        timeout_s=10.0,
        interval_s=0.2,
        is_alive_fn=lambda: (False, "container 'ratrix-test-dead' is not running"),
    )
    elapsed_dead = time.monotonic() - t0
    check(
        "wait_helpers_fail_fast_on_dead_container",
        not tcp_ok
        and not http_ok
        and "exited prematurely" in tcp_detail
        and "exited prematurely" in http_detail
        and elapsed_dead < 1.0,
        f"failed fast in {elapsed_dead:.3f}s",
    )

    # 32. Log preservation into custom --save-logs-dir with manifest credential redaction
    save_test_layout = create_isolated_run_layout(prefix="ratrix-selftest-logs-")
    custom_save_dir = Path(tempfile.mkdtemp(prefix="ratrix-selftest-saved-", dir="/tmp"))
    try:
        (custom_save_dir / "stale-from-previous-run.txt").write_text("old", encoding="utf-8")
        save_test_layout["diagnostic_log_path"].write_text(
            "INFO ratrix: session log line\n", encoding="utf-8"
        )
        save_test_layout["ratrix_stdout_log_path"].write_text(
            "INFO ratrix: stdout log line\n", encoding="utf-8"
        )
        bob_session_log = (
            save_test_layout["run_dir"]
            / "xdg-bob"
            / "state"
            / "ratrix"
            / "logs"
            / "ratrix-session.log"
        )
        bob_session_log.parent.mkdir(parents=True, exist_ok=True)
        bob_session_log.write_text("INFO ratrix: bob session log\n", encoding="utf-8")
        (save_test_layout["run_dir"] / "ratrix-bob-stdout.log").write_text(
            "INFO ratrix: bob stdout log\n", encoding="utf-8"
        )
        manifest_obj = build_stack_manifest(
            runtime="docker",
            run_dir=save_test_layout["run_dir"],
            xdg_root=save_test_layout["xdg_root"],
            homeserver_url="http://127.0.0.1:8008",
            server_name="localhost",
            livekit_url="ws://127.0.0.1:7880",
            jwt_service_url="http://127.0.0.1:8088",
            registration_token="reg-secret-token",
            containers=[],
            accounts={
                "alice": {"username": "alice", "user_id": "@alice:localhost", "password": "alice-secret-pw"}
            },
            rooms={"unencrypted_room_id": "!u:localhost"},
        )
        save_test_layout["manifest_path"].write_text(json.dumps(manifest_obj), encoding="utf-8")
        saved = preserve_run_logs(save_test_layout, custom_save_dir)
        saved_manifest_txt = (custom_save_dir / "stack_manifest.json").read_text(encoding="utf-8")
        logs_ok = (
            not (custom_save_dir / "stale-from-previous-run.txt").exists()
            and (custom_save_dir / "ratrix-session.log").read_text(encoding="utf-8")
            == "INFO ratrix: session log line\n"
            and (custom_save_dir / "ratrix-stdout.log").read_text(encoding="utf-8")
            == "INFO ratrix: stdout log line\n"
            and (custom_save_dir / "ratrix-bob-stdout.log").read_text(encoding="utf-8")
            == "INFO ratrix: bob stdout log\n"
            and (custom_save_dir / "ratrix-bob-session.log").read_text(encoding="utf-8")
            == "INFO ratrix: bob session log\n"
            and "alice-secret-pw" not in saved_manifest_txt
            and "reg-secret-token" not in saved_manifest_txt
            and "<redacted-ephemeral>" in saved_manifest_txt
            and len(saved) == 5
        )
        check(
            "log_preservation_custom_save_dir_and_redaction",
            logs_ok,
            f"saved={len(saved)} files into {custom_save_dir}",
        )
    finally:
        shutil.rmtree(save_test_layout["run_dir"], ignore_errors=True)
        shutil.rmtree(custom_save_dir, ignore_errors=True)

    # 33. Stale binary detection against crates/*.rs and Cargo.toml
    stale_tmp = Path(tempfile.mkdtemp(prefix="ratrix-selftest-stale-", dir="/tmp"))
    try:
        fake_bin = stale_tmp / "ratrix"
        fake_crates = stale_tmp / "crates" / "ratrix" / "src"
        fake_crates.mkdir(parents=True, exist_ok=True)
        fake_rs = fake_crates / "main.rs"
        fake_toml = stale_tmp / "Cargo.toml"
        fake_bin.write_text("bin", encoding="utf-8")
        fake_rs.write_text("fn main() {}\n", encoding="utf-8")
        fake_toml.write_text("[workspace]\n", encoding="utf-8")
        now_t = time.time()
        os.utime(fake_toml, (now_t - 20, now_t - 20))
        os.utime(fake_bin, (now_t - 10, now_t - 10))
        os.utime(fake_rs, (now_t, now_t))
        fresh_when_stale, newest_p, _, _ = check_binary_freshness(
            fake_bin, crates_dir=stale_tmp / "crates", root_cargo_toml=fake_toml
        )
        os.utime(fake_bin, (now_t + 10, now_t + 10))
        fresh_when_new, _, _, _ = check_binary_freshness(
            fake_bin, crates_dir=stale_tmp / "crates", root_cargo_toml=fake_toml
        )
        check(
            "stale_binary_detection",
            (not fresh_when_stale) and newest_p == fake_rs and fresh_when_new,
            f"stale_detected={not fresh_when_stale}, fresh_detected={fresh_when_new}",
        )
    finally:
        shutil.rmtree(stale_tmp, ignore_errors=True)

    # 34. New CLI flags (--binary, --save-logs-dir, --keep-temp, --mode audit, --audit)
    cli_args = parse_args(
        [
            "--mode",
            "audit",
            "--binary",
            "/tmp/custom-ratrix",
            "--save-logs-dir",
            "/tmp/custom-save-dir",
            "--keep-temp",
            "--audit",
        ]
    )
    cli_ok = (
        cli_args.mode == "audit"
        and cli_args.bin == "/tmp/custom-ratrix"
        and cli_args.save_logs_dir == "/tmp/custom-save-dir"
        and cli_args.keep_tmp is True
        and cli_args.audit is True
        and should_start_element_web(parse_args(["--mode", "audit"])) is True
    )
    check("cli_flags_save_logs_keep_temp_binary_audit", cli_ok, "new CLI flags parsed")

    # 35. P01 A/B harness: defaults unchanged, flags parsed, validation, overlay and THP wrapper
    default_args = parse_args([])
    default_ab = build_ratrix_ab_overrides(
        default_args.ratrix_env, default_args.ratrix_ld_preload, default_args.ratrix_thp_off
    )
    base = {"PATH": "/usr/bin", "XDG_CONFIG_HOME": "/iso/config"}
    check(
        "ratrix_ab_defaults_are_noop",
        default_ab.is_empty()
        and apply_ratrix_env_overlay(base, default_ab) == base
        and wrap_ratrix_command(["/bin/ratrix"], default_ab) == ["/bin/ratrix"],
        f"default overrides: {default_ab}",
    )
    ab_args = parse_args(
        [
            "--ratrix-env",
            "GLIBC_TUNABLES=glibc.malloc.arena_max=2:glibc.malloc.mmap_threshold=1048576",
            "--ratrix-env",
            "MALLOC_CONF=background_thread:true,narenas:4",
            "--ratrix-ld-preload",
            "/usr/lib/libjemalloc.so.2",
            "--ratrix-thp-off",
        ]
    )
    ab = build_ratrix_ab_overrides(
        ab_args.ratrix_env,
        ab_args.ratrix_ld_preload,
        ab_args.ratrix_thp_off,
        path_exists=lambda p: p == "/usr/lib/libjemalloc.so.2",
        python_exe="/usr/bin/python3",
    )
    overlaid = apply_ratrix_env_overlay({**base, "LD_PRELOAD": "/opt/existing.so"}, ab)
    check(
        "ratrix_ab_flags_build_overlay_and_wrapper",
        ab.env
        == {
            "GLIBC_TUNABLES": "glibc.malloc.arena_max=2:glibc.malloc.mmap_threshold=1048576",
            "MALLOC_CONF": "background_thread:true,narenas:4",
            "LD_PRELOAD": "/usr/lib/libjemalloc.so.2",
        }
        and overlaid["LD_PRELOAD"] == "/usr/lib/libjemalloc.so.2:/opt/existing.so"
        and overlaid["XDG_CONFIG_HOME"] == "/iso/config"
        and wrap_ratrix_command(["/bin/ratrix"], ab)
        == ["/usr/bin/python3", "-I", "-c", THP_OFF_EXEC_SNIPPET, "/bin/ratrix"],
        f"overlay={ab.env} wrapper={ab.wrapper[:3]}",
    )
    rejected = []
    for bad_pairs, bad_preload in [
        (["NOEQUALS"], None),
        (["1BAD=x"], None),
        (["XDG_CONFIG_HOME=/home/u/.config"], None),
        (["RATRIX_STORE_DIR=/tmp/x"], None),
        (["A=1", "A=2"], None),
        ([], "relative/libjemalloc.so.2"),
        ([], "/nonexistent/libjemalloc.so.2"),
        (["LD_PRELOAD=/a.so"], "/usr/lib/libjemalloc.so.2"),
    ]:
        try:
            build_ratrix_ab_overrides(
                bad_pairs, bad_preload, path_exists=lambda p: p == "/usr/lib/libjemalloc.so.2"
            )
            rejected.append(False)
        except ValueError:
            rejected.append(True)
    check("ratrix_ab_rejects_invalid_and_isolation_breaking_flags", all(rejected), f"rejected={rejected}")
    if sys.platform.startswith("linux") and "THP_enabled" in Path("/proc/self/status").read_text():
        probe_cmd = [
            sys.executable,
            "-I",
            "-c",
            "print([l.split()[1] for l in open('/proc/self/status') if l.startswith('THP_enabled')][0])",
        ]
        thp_ab = build_ratrix_ab_overrides(thp_off=True)
        thp_res = subprocess.run(
            wrap_ratrix_command(probe_cmd, thp_ab), capture_output=True, text=True, check=False
        )
        check(
            "ratrix_ab_thp_off_wrapper_disables_thp_in_child",
            thp_res.returncode == 0 and thp_res.stdout.strip() == "0",
            f"rc={thp_res.returncode} stdout={thp_res.stdout.strip()!r} stderr={thp_res.stderr.strip()!r}",
        )
    else:
        check("ratrix_ab_thp_off_wrapper_disables_thp_in_child", True, "skipped: no THP_enabled in /proc")

    # 32. Dual-client mode flags, Element Web default, isolated store dirs, peer binary + A/B overlay
    dual_args = parse_args(["--mode", "interactive", "--dual-client"])
    dual_with_ew_args = parse_args(["--mode", "interactive", "--dual-client", "--with-element-web"])
    clients2_args = parse_args(["--mode", "interactive", "--clients", "2", "--peer-binary", "/tmp/fake-bob"])
    check(
        "dual_client_element_web_defaults_and_override",
        effective_client_count(dual_args) == 2
        and not should_start_element_web(dual_args)
        and should_start_element_web(dual_with_ew_args)
        and effective_client_count(clients2_args) == 2,
        "dual-client disables Element Web unless --with-element-web is explicit",
    )

    dual_layout = create_isolated_run_layout(prefix="ratrix-selftest-dual-")
    try:
        dual_ab = build_ratrix_ab_overrides(
            ["TEST_AB_FLAG=1"],
            None,
            False,
            path_exists=lambda _p: True,
        )
        specs = build_interactive_client_specs(clients2_args, dual_layout, dual_ab)
        alice_spec, bob_spec = specs[0], specs[1]
        collision_rejected = False
        with mock.patch(
            f"{__name__}.build_isolated_xdg_env",
            return_value={
                "RATRIX_STORE_DIR": str(alice_spec["store_dir"]),
                "XDG_CONFIG_HOME": str(alice_spec["xdg_root"] / "config"),
            },
        ):
            try:
                build_interactive_client_specs(clients2_args, dual_layout, RatrixAbOverrides())
            except ValueError:
                collision_rejected = True
        check(
            "dual_client_isolated_stores_peer_binary_and_ab_overlay",
            len(specs) == 2
            and alice_spec["store_dir"].resolve() != bob_spec["store_dir"].resolve()
            and bob_spec["bin_path"] == Path("/tmp/fake-bob")
            and alice_spec["env"].get("TEST_AB_FLAG") == "1"
            and bob_spec["env"].get("TEST_AB_FLAG") == "1"
            and alice_spec["cmd"] == [str(Path(clients2_args.bin))]
            and bob_spec["cmd"] == ["/tmp/fake-bob"]
            and collision_rejected,
            f"alice={alice_spec['store_dir']} bob={bob_spec['store_dir']} collision_rejected={collision_rejected}",
        )
    finally:
        shutil.rmtree(dual_layout["run_dir"], ignore_errors=True)

    # 33. Graceful child-process termination ordering: SIGINT -> SIGTERM -> SIGKILL
    class _FakeProc:
        def __init__(self, stop_on: str, rc: int = 0) -> None:
            self.stop_on = stop_on
            self.rc = rc
            self.alive = True
            self.events: List[str] = []

        def poll(self) -> Optional[int]:
            return None if self.alive else self.rc

        def send_signal(self, sig: int) -> None:
            if sig == signal.SIGINT:
                self.events.append("sigint")
                if self.stop_on == "sigint":
                    self.alive = False

        def terminate(self) -> None:
            self.events.append("sigterm")
            if self.stop_on == "sigterm":
                self.alive = False

        def kill(self) -> None:
            self.events.append("sigkill")
            if self.stop_on == "sigkill":
                self.alive = False

        def wait(self, timeout: Optional[float] = None) -> int:
            if self.alive:
                raise subprocess.TimeoutExpired(cmd="fake", timeout=timeout or 0.0)
            return self.rc

    p_int = _FakeProc("sigint", 0)
    p_term = _FakeProc("sigterm", 143)
    p_kill = _FakeProc("sigkill", -9)
    codes = terminate_child_processes(
        [("int", p_int), ("term", p_term), ("kill", p_kill)],
        sigint_timeout_s=0.0,
        sigterm_timeout_s=0.0,
    )
    check(
        "interactive_child_termination_escalation_order",
        p_int.events == ["sigint"]
        and p_term.events == ["sigint", "sigterm"]
        and p_kill.events == ["sigint", "sigterm", "sigkill"]
        and codes == {"int": 0, "term": 143, "kill": -9},
        f"events={{int:{p_int.events}, term:{p_term.events}, kill:{p_kill.events}}} codes={codes}",
    )

    passed = sum(1 for _, ok, _ in results if ok)
    total = len(results)
    print(f"[local_test_stack --self-test] {passed}/{total} checks passed")
    return 0 if passed == total else 1


# ---------------------------------------------------------------------------
# CLI Entry Point
# ---------------------------------------------------------------------------


def parse_args(argv: Optional[List[str]] = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Disposable local Matrix (Continuwuity) + LiveKit SFU + MatrixRTC JWT test stack for Ratrix."
    )
    p.add_argument(
        "--mode",
        choices=["auto", "interactive", "audit"],
        default="auto",
        help="Execution mode: 'auto' (unattended E2E + headless audit), 'interactive' (manual QA without auto-kill), or 'audit' (automated ratrix_live_audit.py scorecard)",
    )
    p.add_argument(
        "--audit",
        action="store_true",
        help="Run automated ratrix_live_audit.py interactive scorecard instead of direct manual QA",
    )
    p.add_argument(
        "--runtime",
        choices=list(SUPPORTED_RUNTIMES),
        default=None,
        help="Container runtime override (default: auto-detect preferring kiri, then docker, then podman)",
    )
    p.add_argument(
        "--clients",
        type=int,
        choices=[1, 2],
        default=1,
        help="Number of isolated Ratrix GUI clients to launch in --mode interactive (default: 1)",
    )
    p.add_argument(
        "--dual-client",
        action="store_true",
        help="Convenience flag for manual 2-client QA (--clients 2; disables Element Web unless --with-element-web is set)",
    )
    p.add_argument(
        "--peer-binary",
        "--peer-bin",
        dest="peer_bin",
        default=None,
        metavar="PATH",
        help="Optional Ratrix binary path for Client 2 (@bob) when launching 2 clients (default: --binary)",
    )
    p.add_argument(
        "--binary",
        "--bin",
        dest="bin",
        default="./target/release/ratrix",
        help="Path to Ratrix binary (default: ./target/release/ratrix)",
    )
    p.add_argument(
        "--bind-host",
        default=DEFAULT_BIND_HOST,
        help=f"Loopback bind address (default: {DEFAULT_BIND_HOST})",
    )
    p.add_argument(
        "--server-name",
        default=DEFAULT_SERVER_NAME,
        help=f"Matrix server_name (default: {DEFAULT_SERVER_NAME})",
    )
    p.add_argument(
        "--hs-port",
        type=int,
        default=DEFAULT_HS_PORT,
        help=f"Continuwuity HTTP port (default: {DEFAULT_HS_PORT})",
    )
    p.add_argument(
        "--livekit-port",
        type=int,
        default=DEFAULT_LIVEKIT_PORT,
        help=f"LiveKit SFU WebSocket port (default: {DEFAULT_LIVEKIT_PORT})",
    )
    p.add_argument(
        "--jwt-port",
        type=int,
        default=DEFAULT_JWT_PORT,
        help=f"Built-in MatrixRTC JWT focus HTTP port (default: {DEFAULT_JWT_PORT})",
    )
    p.add_argument(
        "--element-port",
        type=int,
        default=DEFAULT_ELEMENT_PORT,
        help=f"Local Element Web HTTP port (default: {DEFAULT_ELEMENT_PORT})",
    )
    p.add_argument(
        "--continuwuity-image",
        default=DEFAULT_CONTINUWUITY_IMAGE,
        help=f"Continuwuity OCI image (default: {DEFAULT_CONTINUWUITY_IMAGE})",
    )
    p.add_argument(
        "--livekit-image",
        default=DEFAULT_LIVEKIT_IMAGE,
        help=f"LiveKit SFU OCI image (default: {DEFAULT_LIVEKIT_IMAGE})",
    )
    p.add_argument(
        "--element-image",
        default=DEFAULT_ELEMENT_IMAGE,
        help=f"Element Web OCI image (default: {DEFAULT_ELEMENT_IMAGE})",
    )
    p.add_argument(
        "--no-element-web",
        action="store_true",
        help="Disable local Element Web container even in --mode interactive",
    )
    p.add_argument(
        "--with-element-web",
        action="store_true",
        help="Start local Element Web container in non-interactive modes",
    )
    p.add_argument(
        "--no-host-network",
        action="store_true",
        help="Use explicit port mapping (-p) instead of --network host on Linux",
    )
    p.add_argument(
        "--startup-timeout",
        type=float,
        default=60.0,
        help="Max seconds to wait for each container service readiness (default: 60)",
    )
    p.add_argument(
        "--idle-secs",
        type=float,
        default=5.0,
        help="Idle sampling duration in seconds for Ratrix cold-start audit in --mode auto (default: 5)",
    )
    p.add_argument(
        "--max-wait-secs",
        type=float,
        default=300.0,
        help="Safety timeout in seconds for --mode interactive (default: 300)",
    )
    p.add_argument(
        "--share-cycles",
        type=int,
        default=1,
        help="Screenshare cycles to pass to ratrix_live_audit.py in --mode interactive (default: 1)",
    )
    p.add_argument(
        "--require-nvenc",
        action="store_true",
        help="Require NVENC hardware encoder in ratrix_live_audit.py",
    )
    p.add_argument(
        "--expect-screenshare-audio",
        action="store_true",
        help="Require balanced screenshare_audio_started/stopped events in --mode interactive",
    )
    p.add_argument(
        "--expect-voice-note",
        action="store_true",
        help="Require voice-note activity with zero errors in --mode interactive",
    )
    p.add_argument(
        "--alice-password",
        default=None,
        help="Optional explicit password for @alice:localhost (default: random ephemeral)",
    )
    p.add_argument(
        "--bob-password",
        default=None,
        help="Optional explicit password for @bob:localhost (default: random ephemeral)",
    )
    p.add_argument(
        "--keep-temp",
        "--keep-tmp",
        dest="keep_tmp",
        action="store_true",
        help="Preserve /tmp/ratrix-local-test-* directory after exit for debugging",
    )
    p.add_argument(
        "--save-logs-dir",
        default=DEFAULT_SAVE_LOGS_DIR,
        help=f"Persistent directory to copy diagnostic logs on exit (default: {DEFAULT_SAVE_LOGS_DIR})",
    )
    p.add_argument(
        "--ratrix-env",
        action="append",
        default=[],
        metavar="KEY=VAL",
        help="A/B: extra environment variable for the launched Ratrix (repeatable), e.g. "
        "GLIBC_TUNABLES=glibc.malloc.arena_max=2:glibc.malloc.mmap_threshold=1048576. "
        "Isolation variables (XDG_*, RATRIX_STORE_DIR, RATRIX_CACHE_DIR, HOME) are refused. "
        "In audit/auto modes the overlay is applied to ratrix_live_audit.py and inherited by Ratrix",
    )
    p.add_argument(
        "--ratrix-ld-preload",
        default=None,
        metavar="PATH",
        help="A/B: absolute path of a shared allocator to LD_PRELOAD into Ratrix, e.g. /usr/lib/libjemalloc.so.2 "
        "(combine with --ratrix-env MALLOC_CONF=...)",
    )
    p.add_argument(
        "--ratrix-thp-off",
        action="store_true",
        help="A/B: launch Ratrix with transparent huge pages disabled via prctl(PR_SET_THP_DISABLE)",
    )
    p.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline deterministic self-tests without starting containers",
    )
    return p.parse_args(argv)


def main(argv: Optional[List[str]] = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    try:
        args.ratrix_ab = build_ratrix_ab_overrides(
            args.ratrix_env, args.ratrix_ld_preload, args.ratrix_thp_off
        )
    except ValueError as exc:
        print(f"[stack] ERROR: {exc}", file=sys.stderr, flush=True)
        return 2
    if not args.ratrix_ab.is_empty():
        print(f"[stack] Ratrix A/B overrides: {args.ratrix_ab.describe()}", flush=True)

    stack = LocalTestStack(args)

    shutting_down = False

    def _handle_signal(signum: int, _frame: Any) -> None:
        nonlocal shutting_down
        if shutting_down:
            return
        shutting_down = True
        print(f"\n[stack] Received signal {signum}; cleaning up...", flush=True)
        stack.teardown()
        raise SystemExit(128 + signum)

    prev_sigint = signal.signal(signal.SIGINT, _handle_signal)
    prev_sigterm = signal.signal(signal.SIGTERM, _handle_signal)
    try:
        stack.start()
        if args.mode == "auto":
            return run_auto_checks(stack)
        if args.mode == "audit" or args.audit:
            return run_audit_mode(stack)
        return run_interactive_mode(stack)
    except Exception as exc:
        print(f"[stack] ERROR: {exc}", file=sys.stderr, flush=True)
        return 1
    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        signal.signal(signal.SIGTERM, prev_sigterm)
        stack.teardown()


if __name__ == "__main__":
    raise SystemExit(main())
