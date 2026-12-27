#!/usr/bin/env python3
"""13-phase interactive & hands-free performance baseline & release-comparison harness for Ratrix.

Uses Python 3 standard library only and reuses the existing /proc, FD/memfd, smaps,
and nvidia-smi sampling primitives from scripts/ratrix_live_audit.py and
scripts/ratrix_mem_probe.py.
"""

from __future__ import annotations

import argparse
import contextlib
import dataclasses
import datetime as dt
import hashlib
import io
import json
import math
import os
import platform
import re
import select
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple

try:
    import termios
    import tty
except ImportError:  # pragma: no cover - non-POSIX platforms (Windows)
    termios = None  # type: ignore[assignment]
    tty = None  # type: ignore[assignment]

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

import local_test_stack  # noqa: E402
import ratrix_live_audit as live_audit  # noqa: E402
import ratrix_mem_probe as mem_probe  # noqa: E402


SCHEMA_VERSION = 1
DEFAULT_OUTPUT_DIR = "docs/perf/baselines"
DEFAULT_SAMPLE_SECONDS = 15.0
DEFAULT_SAMPLE_INTERVAL = 0.5
DEFAULT_SETTLE_SECONDS = 10.0
PERF_STATE_FILE_ENV = "RATRIX_PERF_STATE_FILE"
PERF_CONTROL_FILE_ENV = "RATRIX_PERF_CONTROL_FILE"
DEFAULT_PHASE_TIMEOUT_SECONDS = 90.0
AUTO_STARTUP_GRACE_SECS = 10.0
AUTO_POLL_INTERVAL_SECS = 0.1
AUTO_DEBOUNCE_SECS: Dict[str, float] = {
    "logged_out_idle": 1.5,
    "logged_in_idle": 3.0,
    "voice_call_encrypted": 2.0,
    "post_voice_call": 0.0,
    "local_share_1080p60": 2.0,
    "post_local_share": 0.0,
    "remote_share_1080p60": 2.0,
    "remote_share_stopped_watching": 0.0,
    "post_remote_share": 0.0,
    "post_full_disconnect": 0.0,
    "closed_to_tray": 0.0,
    "reopened_from_tray": 0.0,
    "app_shutdown": 0.0,
}
AUTO_PHASE_HINTS: Dict[str, str] = {
    "logged_out_idle": "stay on login screen",
    "logged_in_idle": "login + sync",
    "voice_call_encrypted": "join E2EE voice",
    "post_voice_call": "leave voice call",
    "local_share_1080p60": "start 1080p60 share",
    "post_local_share": "stop local share",
    "remote_share_1080p60": "watch peer share",
    "remote_share_stopped_watching": "Stop Watching",
    "post_remote_share": "peer stop/disconnect",
    "post_full_disconnect": "leave call",
    "closed_to_tray": "close window to tray",
    "reopened_from_tray": "reopen from tray",
    "app_shutdown": "quit UI or Enter/q",
}
_JUMPABLE_TARGET_PHASES = frozenset({
    "logged_in_idle",
    "voice_call_encrypted",
    "local_share_1080p60",
    "remote_share_1080p60",
})
DEFAULT_SHUTDOWN_BUDGET_MS = 5000.0
DEFAULT_SHUTDOWN_HARD_TIMEOUT_MS = 15000.0

# Exact marker strings verified by .github/workflows/release.yml.
NVENC_BINARY_MARKER = b"Using NVIDIA HW encoder (NVENC) for H264"
VAAPI_BINARY_MARKER = b"VAAPI is supported."

# Regression thresholds for --compare / --diff.
DEFAULT_THRESHOLDS: Dict[str, Any] = {
    "rss_abs_reg_mb": 25.0,
    "rss_abs_warn_mb": 12.5,
    "rss_pct_reg": 15.0,
    "rss_pct_warn": 7.5,
    "private_dirty_abs_reg_mb": 15.0,
    "private_dirty_abs_warn_mb": 7.5,
    "private_dirty_pct_reg": 15.0,
    "private_dirty_pct_warn": 7.5,
    "private_total_shift_max_mb": 15.0,
    "pss_abs_reg_mb": 25.0,
    "pss_abs_warn_mb": 15.0,
    "pss_pct_reg": 15.0,
    "pss_pct_warn": 10.0,
    "heap_abs_reg_mb": 15.0,
    "heap_abs_warn_mb": 7.5,
    "anon_abs_reg_mb": 15.0,
    "anon_abs_warn_mb": 7.5,
    "heap_plus_anon_abs_reg_mb": 20.0,
    "heap_plus_anon_abs_warn_mb": 10.0,
    "heap_plus_anon_pct_reg": 25.0,
    "heap_plus_anon_pct_warn": 15.0,
    "vram_abs_reg_mb": 20.0,
    "vram_abs_warn_mb": 10.0,
    "tray_vram_max_reg_mb": 5.0,
    "shared_mapping_rss_ratio": 0.70,
    "threads_reg": 3,
    "threads_warn": 1,
    "fds_reg": 10,
    "fds_warn": 4,
    "pipewire_memfd_count_reg": 2,
    "pipewire_memfd_count_warn": 0,
    "pipewire_memfd_mb_reg": 16.0,
    "pipewire_memfd_mb_warn": 4.0,
    "nvidia_dev_fds_reg": 2,
    "nvidia_dev_fds_warn": 0,
    "cpu_idle_reg_pp": 2.0,
    "cpu_idle_warn_pp": 1.0,
    "cpu_post_share_reg_pp": 5.0,
    "cpu_post_share_warn_pp": 2.5,
    "cpu_active_reg_pp": 10.0,
    "cpu_active_warn_pp": 5.0,
    "shutdown_budget_ms": DEFAULT_SHUTDOWN_BUDGET_MS,
    "shutdown_warn_delta_ms": 1000.0,
}

IDLE_CPU_PHASES = frozenset({
    "logged_out_idle",
    "logged_in_idle",
    "post_voice_call",
    "post_full_disconnect",
    "closed_to_tray",
    "reopened_from_tray",
})
POST_SHARE_CPU_PHASES = frozenset({
    "post_local_share",
    "remote_share_stopped_watching",
    "post_remote_share",
})

SMAPS_ROLLUP_FIELD_MAP: Tuple[Tuple[str, str], ...] = (
    ("Private_Dirty", "private_dirty_mb"),
    ("Private_Clean", "private_clean_mb"),
    ("Shared_Clean", "shared_clean_mb"),
    ("Pss", "pss_mb"),
    ("Pss_File", "pss_file_mb"),
    ("FilePmdMapped", "file_pmd_mapped_mb"),
    ("AnonHugePages", "anon_huge_pages_mb"),
)
SMAPS_ROLLUP_KEY_BY_PROC_NAME: Dict[str, str] = dict(SMAPS_ROLLUP_FIELD_MAP)
SMAPS_ROLLUP_EXTRA_KEYS: Tuple[str, ...] = (
    "private_clean_mb",
    "shared_clean_mb",
    "pss_mb",
    "pss_file_mb",
    "file_pmd_mapped_mb",
    "anon_huge_pages_mb",
)
DIRTY_BUCKET_KEYS: Tuple[str, ...] = tuple(
    field for _bucket, field in mem_probe.DIRTY_SUB_BUCKETS
)
_SMAPS_ROLLUP_LINE_RE = re.compile(r"^\s*([A-Za-z_]+):\s+(\d+)\s+kB\b")


@dataclasses.dataclass(frozen=True)
class PhaseSpec:
    index: int
    name: str
    title: str
    instruction: str
    settle_before_sample: bool = False
    is_shutdown: bool = False


PHASES: Tuple[PhaseSpec, ...] = (
    PhaseSpec(
        1,
        "logged_out_idle",
        "Logged-out idle",
        "Fresh launch on login screen (before signing in). Leave untouched, then press Enter.",
    ),
    PhaseSpec(
        2,
        "logged_in_idle",
        "Logged-in idle",
        "Sign in, wait for initial sync to finish, and stay idle on the main window. Press Enter.",
    ),
    PhaseSpec(
        3,
        "voice_call_encrypted",
        "E2EE voice call",
        "Join an E2EE voice call (no screenshare). Wait until connected, then press Enter.",
    ),
    PhaseSpec(
        4,
        "post_voice_call",
        "Post-voice recovery",
        "Leave the voice call now, then press Enter immediately (settle countdown runs first).",
        settle_before_sample=True,
    ),
    PhaseSpec(
        5,
        "local_share_1080p60",
        "Local share 1080p60",
        "Rejoin the E2EE call and start sharing your local screen at 1080p60. Press Enter once live.",
    ),
    PhaseSpec(
        6,
        "post_local_share",
        "Post-local-share recovery",
        "Stop your own screenshare while staying in the call, then press Enter immediately.",
        settle_before_sample=True,
    ),
    PhaseSpec(
        7,
        "remote_share_1080p60",
        "Remote share 1080p60",
        "Watch another Ratrix user's default 1080p60 screenshare. Press Enter once rendering smoothly.",
    ),
    PhaseSpec(
        8,
        "remote_share_stopped_watching",
        "Remote share stopped watching",
        "Click Stop Watching on @alice while @bob keeps sharing 1080p60, then press Enter immediately.",
        settle_before_sample=True,
    ),
    PhaseSpec(
        9,
        "post_remote_share",
        "Post-remote-share recovery",
        "Stop the peer screenshare (peer closes automatically under --local-stack), then press Enter immediately.",
        settle_before_sample=True,
    ),
    PhaseSpec(
        10,
        "post_full_disconnect",
        "Post-full-disconnect recovery",
        "Disconnect from the call completely back to the main window, then press Enter immediately.",
        settle_before_sample=True,
    ),
    PhaseSpec(
        11,
        "closed_to_tray",
        "Closed to tray",
        "Close the main window to the system tray (X button), then press Enter immediately (settle countdown runs first).",
        settle_before_sample=True,
    ),
    PhaseSpec(
        12,
        "reopened_from_tray",
        "Reopened from tray",
        "Reopen the main window from the system tray, then press Enter immediately (settle countdown runs first).",
        settle_before_sample=True,
    ),
    PhaseSpec(
        13,
        "app_shutdown",
        "App shutdown",
        "Press Enter to send SIGTERM and measure exit time, or type 'manual' + Enter to quit from the UI.",
        is_shutdown=True,
    ),
)

PHASE_BY_NAME: Dict[str, PhaseSpec] = {p.name: p for p in PHASES}
PHASE_NAMES: Tuple[str, ...] = tuple(p.name for p in PHASES)

RECOVERY_DELTA_SPECS: Tuple[Tuple[str, str, str], ...] = (
    ("post_voice_vs_idle_delta", "logged_in_idle", "post_voice_call"),
    ("post_local_share_vs_voice_delta", "voice_call_encrypted", "post_local_share"),
    ("stopped_watching_vs_voice_delta", "voice_call_encrypted", "remote_share_stopped_watching"),
    ("post_remote_share_vs_voice_delta", "voice_call_encrypted", "post_remote_share"),
    ("post_full_disconnect_vs_idle_delta", "logged_in_idle", "post_full_disconnect"),
    ("closed_to_tray_vs_post_disconnect_delta", "post_full_disconnect", "closed_to_tray"),
    ("reopened_from_tray_vs_idle_delta", "logged_in_idle", "reopened_from_tray"),
)


class BaselineError(RuntimeError):
    """User-facing error printed without a traceback."""


# --- pure helpers ---------------------------------------------------------


def _round_opt(value: Optional[float], digits: int = 2) -> Optional[float]:
    return None if value is None else round(float(value), digits)


def _percentile(values: Sequence[float], q: float) -> Optional[float]:
    if not values:
        return None
    ordered = sorted(values)
    idx = max(0, min(len(ordered) - 1, math.ceil(q * len(ordered)) - 1))
    return float(ordered[idx])


def _mean_opt(values: Sequence[Optional[float]]) -> Optional[float]:
    known = [float(v) for v in values if v is not None]
    return round(statistics.mean(known), 2) if known else None


def _max_opt(values: Sequence[Optional[float]]) -> Optional[float]:
    known = [v for v in values if v is not None]
    return max(known) if known else None


def _last_known(values: Sequence[Optional[float]]) -> Optional[float]:
    return values[-1] if values else None


def _sub_opt(base: Optional[float], current: Optional[float], digits: int = 2) -> Optional[float]:
    if base is None or current is None:
        return None
    return round(float(current) - float(base), digits)


def _sub_int_opt(base: Optional[int], current: Optional[int]) -> Optional[int]:
    if base is None or current is None:
        return None
    return int(current) - int(base)


def sanitize_filename_label(label: str) -> str:
    cleaned = re.sub(r"[^A-Za-z0-9._+-]+", "_", label.strip()).strip("._")
    return cleaned or "baseline"


def parse_skip_phases(raw: Optional[str]) -> List[str]:
    if not raw or not raw.strip():
        return []
    skipped: List[str] = []
    seen = set()
    invalid: List[str] = []
    for tok in raw.split(","):
        name = tok.strip()
        if not name:
            continue
        if name not in PHASE_BY_NAME:
            invalid.append(name)
        elif name not in seen:
            seen.add(name)
            skipped.append(name)
    if invalid:
        raise BaselineError(
            f"unknown phase(s) in --skip-phases: {', '.join(invalid)}. "
            f"Valid phases: {', '.join(PHASE_NAMES)}"
        )
    if len(skipped) >= len(PHASE_NAMES):
        raise BaselineError(f"cannot skip all {len(PHASES)} phases")
    return skipped


def is_pipewire_memfd_name(path: str) -> bool:
    low = path.lower()
    return "memfd" in low and "pipewire" in low


def is_nvidia_dev_path(path: str) -> bool:
    return path.startswith("/dev/nvidia")


def extract_fd_metrics(fd_snap: Dict[str, Any]) -> Dict[str, int]:
    """Derive FD, PipeWire memfd, and /dev/nvidia* FD counts from ratrix_live_audit.snapshot_fds()."""
    by_cat: Dict[str, int] = fd_snap.get("by_category") or {}
    pw_memfd_count = 0
    nvidia_dev_fds = 0
    for target, count in by_cat.items():
        if is_pipewire_memfd_name(target):
            pw_memfd_count += int(count)
        if is_nvidia_dev_path(target):
            nvidia_dev_fds += int(count)
    return {
        "fds_total": int(fd_snap.get("total", 0)),
        "pipewire_memfd_count": pw_memfd_count,
        "nvidia_dev_fds": nvidia_dev_fds,
    }


def parse_smaps_rollup_metrics(text: str) -> Dict[str, Optional[float]]:
    """Parse key /proc/<pid>/smaps_rollup counters into MiB, returning None for absent keys."""
    out: Dict[str, Optional[float]] = {metric: None for _, metric in SMAPS_ROLLUP_FIELD_MAP}
    for line in text.splitlines():
        match = _SMAPS_ROLLUP_LINE_RE.match(line)
        if not match:
            continue
        metric_key = SMAPS_ROLLUP_KEY_BY_PROC_NAME.get(match.group(1))
        if metric_key is not None:
            out[metric_key] = round(int(match.group(2)) / 1024.0, 2)
    return out


def read_proc_smaps_rollup_metrics(pid: int) -> Dict[str, Optional[float]]:
    """Read /proc/<pid>/smaps_rollup once per tick into MiB metrics."""
    try:
        text = Path(f"/proc/{pid}/smaps_rollup").read_text(
            encoding="utf-8", errors="replace"
        )
    except OSError:
        return {metric: None for _, metric in SMAPS_ROLLUP_FIELD_MAP}
    return parse_smaps_rollup_metrics(text)


def compute_smaps_phase_metrics(maps: Sequence[Dict[str, Any]]) -> Dict[str, float]:
    """Derive heap, anon, PipeWire memfd RSS, and Private_Dirty sub-buckets (MiB) from parse_smaps()."""
    buckets, _top = mem_probe.summarize_mappings(maps)
    pw_memfd_kib = sum(int(m.get("Rss", 0)) for m in maps if is_pipewire_memfd_name(str(m.get("path", ""))))
    out: Dict[str, float] = {
        "heap_mb": round(buckets["heap"]["Rss"] / 1024.0, 2),
        "anon_mb": round(buckets["anon"]["Rss"] / 1024.0, 2),
        "pipewire_memfd_mb": round(pw_memfd_kib / 1024.0, 2),
    }
    out.update(mem_probe.summarize_dirty_buckets_mb(buckets))
    return out


def detect_binary_markers(
    path: Path,
    markers: Sequence[bytes] = (NVENC_BINARY_MARKER, VAAPI_BINARY_MARKER),
    chunk_size: int = 1024 * 1024,
) -> Dict[bytes, bool]:
    """Scan a binary file in chunks (with boundary overlap) for literal marker bytes."""
    found = {m: False for m in markers}
    if not markers:
        return found
    overlap_len = max(len(m) for m in markers) - 1
    tail = b""
    with path.open("rb") as fh:
        while not all(found.values()):
            chunk = fh.read(chunk_size)
            if not chunk:
                break
            window = tail + chunk
            for marker in markers:
                if not found[marker] and marker in window:
                    found[marker] = True
            tail = window[-overlap_len:] if overlap_len > 0 else b""
    return found


def sha256_file(path: Path, chunk_size: int = 1024 * 1024) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as fh:
        while True:
            chunk = fh.read(chunk_size)
            if not chunk:
                break
            digest.update(chunk)
    return digest.hexdigest()


def parse_os_release_pretty_name(text: str) -> Optional[str]:
    for line in text.splitlines():
        key, sep, value = line.partition("=")
        if sep and key.strip() == "PRETTY_NAME":
            return value.strip().strip('"').strip("'") or None
    return None


def parse_cpuinfo_model_name(text: str) -> Optional[str]:
    for line in text.splitlines():
        key, sep, value = line.partition(":")
        if sep and key.strip() == "model name":
            return value.strip() or None
    return None


def _phase_has_vram_telemetry(phase: Optional[Dict[str, Any]]) -> bool:
    if not isinstance(phase, dict) or phase.get("status") != "completed":
        return False
    if phase.get("vram_source") is not None:
        return True
    vram = phase.get("vram_mb")
    if isinstance(vram, dict):
        return any(isinstance(vram.get(k), (int, float)) for k in ("avg", "max", "end"))
    return isinstance(vram, (int, float))


def apply_tray_vram_teardown(phases: Dict[str, Any]) -> None:
    """Record 0.0 MiB VRAM for closed_to_tray when NVIDIA telemetry was active earlier and PID disappeared."""
    tray = phases.get("closed_to_tray")
    if not isinstance(tray, dict) or tray.get("status") != "completed":
        return
    if _phase_has_vram_telemetry(tray):
        return
    earlier_has_vram = any(
        _phase_has_vram_telemetry(phases.get(spec.name))
        for spec in PHASES
        if spec.index < PHASE_BY_NAME["closed_to_tray"].index
    )
    if earlier_has_vram:
        tray["vram_mb"] = {"avg": 0.0, "max": 0.0, "end": 0.0}


def summarize_phase_samples(
    samples: Sequence[Dict[str, Any]],
    end_smaps: Dict[str, float],
    end_fds: Dict[str, int],
    duration_s: float,
    settle_s: float = 0.0,
    *,
    missing_vram_is_zero: bool = False,
) -> Dict[str, Any]:
    rss_vals = [s.get("rss_mb") for s in samples]
    rss_known = [float(v) for v in rss_vals if v is not None]
    pd_vals = [s.get("private_dirty_mb") for s in samples]
    pc_vals = [s.get("private_clean_mb") for s in samples]
    sc_vals = [s.get("shared_clean_mb") for s in samples]
    pss_vals = [s.get("pss_mb") for s in samples]
    pss_file_vals = [s.get("pss_file_mb") for s in samples]
    file_pmd_vals = [s.get("file_pmd_mapped_mb") for s in samples]
    anon_huge_vals = [s.get("anon_huge_pages_mb") for s in samples]
    raw_vram_vals = [s.get("vram_mb") for s in samples]
    vram_vals: List[Optional[float]] = (
        [0.0 if v is None else float(v) for v in raw_vram_vals]
        if missing_vram_is_zero
        else list(raw_vram_vals)
    )
    thread_vals = [s.get("threads") for s in samples]
    fd_vals = [s.get("fds_total") for s in samples]
    cpu_vals = [s.get("cpu_pct") for s in samples]
    vram_sources = [s.get("vram_source") for s in samples if s.get("vram_source")]

    end_threads_raw = _last_known(thread_vals)
    max_threads_raw = _max_opt(thread_vals)
    max_fd_candidates = [int(v) for v in fd_vals if v is not None]
    if "fds_total" in end_fds:
        max_fd_candidates.append(int(end_fds["fds_total"]))

    return {
        "status": "completed",
        "sample_count": len(samples),
        "duration_s": round(float(duration_s), 2),
        "settle_s": round(float(settle_s), 2),
        "rss_mb": {
            "avg": _mean_opt(rss_vals),
            "p95": _round_opt(_percentile(rss_known, 0.95)),
            "max": _round_opt(_max_opt(rss_vals)),
            "end": _round_opt(_last_known(rss_vals)),
        },
        "private_dirty_mb": {
            "avg": _mean_opt(pd_vals),
            "max": _round_opt(_max_opt(pd_vals)),
            "end": _round_opt(_last_known(pd_vals)),
        },
        "private_clean_mb": {"end": _round_opt(_last_known(pc_vals))},
        "shared_clean_mb": {"end": _round_opt(_last_known(sc_vals))},
        "pss_mb": {
            "avg": _mean_opt(pss_vals),
            "max": _round_opt(_max_opt(pss_vals)),
            "end": _round_opt(_last_known(pss_vals)),
        },
        "pss_file_mb": {"end": _round_opt(_last_known(pss_file_vals))},
        "file_pmd_mapped_mb": {"end": _round_opt(_last_known(file_pmd_vals))},
        "anon_huge_pages_mb": {"end": _round_opt(_last_known(anon_huge_vals))},
        "heap_mb": {"end": _round_opt(end_smaps.get("heap_mb"))},
        "anon_mb": {"end": _round_opt(end_smaps.get("anon_mb"))},
        **{k: {"end": _round_opt(end_smaps.get(k))} for k in DIRTY_BUCKET_KEYS},
        "vram_mb": {
            "avg": _mean_opt(vram_vals),
            "max": _round_opt(_max_opt(vram_vals)),
            "end": _round_opt(_last_known(vram_vals)),
        },
        "vram_source": vram_sources[-1] if vram_sources else None,
        "threads": {
            "avg": _mean_opt(thread_vals),
            "max": int(max_threads_raw) if max_threads_raw is not None else None,
            "end": int(end_threads_raw) if end_threads_raw is not None else None,
        },
        "fds_total": {
            "max": max(max_fd_candidates) if max_fd_candidates else None,
            "end": int(end_fds["fds_total"]) if "fds_total" in end_fds else None,
        },
        "pipewire_memfd_count": {
            "end": int(end_fds["pipewire_memfd_count"]) if "pipewire_memfd_count" in end_fds else None,
        },
        "pipewire_memfd_mb": {"end": _round_opt(end_smaps.get("pipewire_memfd_mb"))},
        "nvidia_dev_fds": {
            "end": int(end_fds["nvidia_dev_fds"]) if "nvidia_dev_fds" in end_fds else None,
        },
        "cpu_pct": {
            "avg": _mean_opt(cpu_vals),
            "max": _round_opt(_max_opt(cpu_vals)),
        },
    }


def _nested_end(phase: Optional[Dict[str, Any]], key: str) -> Optional[float]:
    if not phase or phase.get("status") != "completed":
        return None
    val = phase.get(key)
    if isinstance(val, dict):
        return val.get("end")
    return None


def compute_recovery_deltas(phases: Dict[str, Any]) -> Dict[str, Optional[Dict[str, Any]]]:
    deltas: Dict[str, Optional[Dict[str, Any]]] = {}
    for delta_name, from_name, to_name in RECOVERY_DELTA_SPECS:
        src = phases.get(from_name)
        dst = phases.get(to_name)
        if not src or not dst or src.get("status") != "completed" or dst.get("status") != "completed":
            deltas[delta_name] = None
            continue
        deltas[delta_name] = {
            "from_phase": from_name,
            "to_phase": to_name,
            "rss_mb": _sub_opt(_nested_end(src, "rss_mb"), _nested_end(dst, "rss_mb")),
            "private_dirty_mb": _sub_opt(_nested_end(src, "private_dirty_mb"), _nested_end(dst, "private_dirty_mb")),
            "private_clean_mb": _sub_opt(_nested_end(src, "private_clean_mb"), _nested_end(dst, "private_clean_mb")),
            "shared_clean_mb": _sub_opt(_nested_end(src, "shared_clean_mb"), _nested_end(dst, "shared_clean_mb")),
            "pss_mb": _sub_opt(_nested_end(src, "pss_mb"), _nested_end(dst, "pss_mb")),
            "pss_file_mb": _sub_opt(_nested_end(src, "pss_file_mb"), _nested_end(dst, "pss_file_mb")),
            "file_pmd_mapped_mb": _sub_opt(
                _nested_end(src, "file_pmd_mapped_mb"), _nested_end(dst, "file_pmd_mapped_mb")
            ),
            "anon_huge_pages_mb": _sub_opt(
                _nested_end(src, "anon_huge_pages_mb"), _nested_end(dst, "anon_huge_pages_mb")
            ),
            "heap_mb": _sub_opt(_nested_end(src, "heap_mb"), _nested_end(dst, "heap_mb")),
            "anon_mb": _sub_opt(_nested_end(src, "anon_mb"), _nested_end(dst, "anon_mb")),
            "vram_mb": _sub_opt(_nested_end(src, "vram_mb"), _nested_end(dst, "vram_mb")),
            "threads": _sub_int_opt(_nested_end(src, "threads"), _nested_end(dst, "threads")),
            "fds_total": _sub_int_opt(_nested_end(src, "fds_total"), _nested_end(dst, "fds_total")),
            "pipewire_memfd_count": _sub_int_opt(
                _nested_end(src, "pipewire_memfd_count"), _nested_end(dst, "pipewire_memfd_count")
            ),
            "pipewire_memfd_mb": _sub_opt(
                _nested_end(src, "pipewire_memfd_mb"), _nested_end(dst, "pipewire_memfd_mb")
            ),
            "nvidia_dev_fds": _sub_int_opt(_nested_end(src, "nvidia_dev_fds"), _nested_end(dst, "nvidia_dev_fds")),
        }
    return deltas


def compute_shutdown_check(
    shutdown_phase: Optional[Dict[str, Any]],
    budget_ms: float = DEFAULT_SHUTDOWN_BUDGET_MS,
) -> Dict[str, Any]:
    if not shutdown_phase or shutdown_phase.get("status") != "completed":
        return {
            "shutdown_ms": None,
            "budget_ms": round(float(budget_ms), 2),
            "status": "SKIPPED",
            "hung": False,
            "timed_out": False,
        }
    shutdown_ms = shutdown_phase.get("shutdown_ms")
    timed_out = bool(shutdown_phase.get("timed_out"))
    already_exited = bool(shutdown_phase.get("already_exited"))
    if already_exited and shutdown_ms is None:
        return {
            "shutdown_ms": None,
            "budget_ms": round(float(budget_ms), 2),
            "status": "UNKNOWN",
            "hung": False,
            "timed_out": False,
        }
    hung = timed_out or (shutdown_ms is not None and float(shutdown_ms) > float(budget_ms))
    return {
        "shutdown_ms": _round_opt(shutdown_ms),
        "budget_ms": round(float(budget_ms), 2),
        "status": "FAIL" if hung else "PASS",
        "hung": hung,
        "timed_out": timed_out,
    }


def serialize_report(report: Dict[str, Any]) -> str:
    return json.dumps(report, indent=2, sort_keys=False) + "\n"


def deserialize_report(text: str) -> Dict[str, Any]:
    data = json.loads(text)
    if not isinstance(data, dict) or "phases" not in data or not isinstance(data["phases"], dict):
        raise BaselineError("invalid baseline JSON: missing top-level 'phases' object")
    if "provenance" not in data or not isinstance(data["provenance"], dict):
        raise BaselineError("invalid baseline JSON: missing top-level 'provenance' object")
    return data


def load_report(path: Path) -> Dict[str, Any]:
    try:
        return deserialize_report(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise BaselineError(f"cannot load baseline {path}: {exc}") from exc


# --- provenance & sampling ------------------------------------------------


def _run_git(args: Sequence[str]) -> Optional[str]:
    try:
        res = subprocess.run(
            ["git", *args],
            capture_output=True,
            text=True,
            timeout=5.0,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if res.returncode != 0:
        return None
    return res.stdout.strip()


def resolve_default_version() -> str:
    return _run_git(["describe", "--tags", "--always", "--dirty"]) or "unknown"


def _resolve_pid_binary(pid: int) -> Optional[Path]:
    try:
        exe = os.readlink(f"/proc/{pid}/exe")
    except OSError:
        return None
    cleaned = exe.removesuffix(" (deleted)")
    path = Path(cleaned)
    return path if path.exists() else None


def collect_provenance(
    version: str,
    binary_path: Optional[Path],
    attach_mode: bool,
    extra_args: Sequence[str] = (),
    *,
    local_stack: bool = False,
    peer_on_same_host: bool = False,
) -> Dict[str, Any]:
    git_commit = _run_git(["rev-parse", "--short=12", "HEAD"])
    git_status = _run_git(["status", "--porcelain"])
    git_dirty: Optional[bool] = None if git_status is None else bool(git_status)

    binary_sha256: Optional[str] = None
    binary_size_mb: Optional[float] = None
    nvenc_compiled: Optional[bool] = None
    vaapi_compiled: Optional[bool] = None
    if binary_path is not None and binary_path.is_file():
        try:
            binary_size_mb = round(binary_path.stat().st_size / (1024.0 * 1024.0), 2)
            binary_sha256 = sha256_file(binary_path)
            markers = detect_binary_markers(binary_path)
            nvenc_compiled = markers[NVENC_BINARY_MARKER]
            vaapi_compiled = markers[VAAPI_BINARY_MARKER]
        except OSError:
            pass

    try:
        os_name = parse_os_release_pretty_name(
            Path("/etc/os-release").read_text(encoding="utf-8", errors="replace")
        )
    except OSError:
        os_name = None
    if not os_name:
        os_name = platform.platform()

    try:
        cpu_name = parse_cpuinfo_model_name(
            Path("/proc/cpuinfo").read_text(encoding="utf-8", errors="replace")
        )
    except OSError:
        cpu_name = None
    if not cpu_name:
        cpu_name = platform.processor() or platform.machine() or "unknown"

    gpu_name: Optional[str] = None
    driver_version: Optional[str] = None
    if shutil.which("nvidia-smi") is not None:
        gpu_out = mem_probe._run_nvidia_smi(["--query-gpu=name,driver_version", "--format=csv,noheader"])
        if gpu_out and gpu_out.strip():
            parts = [p.strip() for p in gpu_out.strip().splitlines()[0].split(",", 1)]
            if parts and parts[0]:
                gpu_name = parts[0]
            if len(parts) > 1 and parts[1]:
                driver_version = parts[1]

    xdg_session = os.environ.get("XDG_SESSION_TYPE", "").strip()
    xdg_desktop = os.environ.get("XDG_CURRENT_DESKTOP", "").strip()
    if xdg_session and xdg_desktop:
        session_type = f"{xdg_session} ({xdg_desktop})"
    else:
        session_type = xdg_session or xdg_desktop or "unknown"

    return {
        "version": version,
        "git_commit": git_commit,
        "git_dirty": git_dirty,
        "timestamp_utc": dt.datetime.now(dt.timezone.utc).isoformat(timespec="seconds"),
        "mode": "attach" if attach_mode else "launch",
        "binary_path": str(binary_path) if binary_path is not None else None,
        "binary_sha256": binary_sha256,
        "binary_size_mb": binary_size_mb,
        "nvenc_compiled": nvenc_compiled,
        "vaapi_compiled": vaapi_compiled,
        "os": os_name,
        "kernel": platform.release(),
        "cpu": cpu_name,
        "gpu": gpu_name,
        "driver_version": driver_version,
        "session_type": session_type,
        "local_stack": bool(local_stack),
        "peer_on_same_host": bool(peer_on_same_host),
        "extra_args": list(extra_args),
    }


def _pid_is_alive(pid: int, proc: Optional[subprocess.Popen[bytes]]) -> Tuple[bool, Optional[int]]:
    if proc is not None:
        code = proc.poll()
        return (code is None, code)
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return (False, None)
    except PermissionError:
        return (True, None)
    # Treat zombie state as exited for attached PIDs.
    try:
        stat_text = mem_probe._read(f"/proc/{pid}/stat")
        state = stat_text.rsplit(")", 1)[1].split()[0]
        if state == "Z":
            return (False, None)
    except (OSError, IndexError):
        return (False, None)
    return (True, None)


def _sample_gpu_vram(pid: int, has_nvidia_smi: bool) -> Tuple[Optional[float], Optional[str]]:
    if not has_nvidia_smi:
        return None, None
    gpu = mem_probe.collect_gpu(pid)
    return gpu.get("process_vram_mib"), gpu.get("source")


def sample_tick(
    pid: int,
    cpu_prev: Optional[Tuple[int, float]],
    cpu_starttime: Optional[int],
    hz: int,
    has_nvidia_smi: bool,
) -> Tuple[Dict[str, Any], Tuple[int, float], int]:
    rss_mb = live_audit.read_proc_rss_mb(pid)
    rollup = read_proc_smaps_rollup_metrics(pid)
    threads = live_audit.read_proc_threads(pid)
    fds_total = live_audit.read_proc_fds(pid)
    try:
        cpu_cur, starttime = mem_probe.read_cpu_sample(pid)
    except OSError as exc:
        raise BaselineError(f"process {pid} exited during sampling") from exc
    if cpu_starttime is not None and starttime != cpu_starttime:
        raise BaselineError(f"pid {pid} was reused during sampling")
    cpu_pct = mem_probe.cpu_percent(cpu_prev, cpu_cur, hz) if cpu_prev is not None else None
    vram_mb, vram_source = _sample_gpu_vram(pid, has_nvidia_smi)
    sample = {
        "rss_mb": rss_mb,
        "private_dirty_mb": rollup["private_dirty_mb"],
        "private_clean_mb": rollup["private_clean_mb"],
        "shared_clean_mb": rollup["shared_clean_mb"],
        "pss_mb": rollup["pss_mb"],
        "pss_file_mb": rollup["pss_file_mb"],
        "file_pmd_mapped_mb": rollup["file_pmd_mapped_mb"],
        "anon_huge_pages_mb": rollup["anon_huge_pages_mb"],
        "vram_mb": vram_mb,
        "vram_source": vram_source,
        "threads": threads,
        "fds_total": fds_total,
        "cpu_pct": cpu_pct,
    }
    return sample, cpu_cur, starttime


def collect_phase_end_deep_metrics(pid: int) -> Tuple[Dict[str, float], Dict[str, int]]:
    try:
        smaps_text = mem_probe._read(f"/proc/{pid}/smaps")
    except OSError as exc:
        raise BaselineError(f"cannot read /proc/{pid}/smaps: {exc}") from exc
    end_smaps = compute_smaps_phase_metrics(mem_probe.parse_smaps(smaps_text))
    end_fds = extract_fd_metrics(live_audit.snapshot_fds(pid))
    return end_smaps, end_fds


def _format_status_line(text: str, columns: Optional[int] = None) -> str:
    """Single-line status clamped to `columns - 1` (minimum 20) so TTY `\\r` never wraps."""
    cols = shutil.get_terminal_size((80, 24)).columns if columns is None else int(columns)
    limit = max(20, cols - 1)
    clean = " ".join(text.replace("\r", " ").replace("\n", " ").split())
    if len(clean) <= limit:
        return clean
    return clean[: limit - 1] + "…"


class _StatusLinePrinter:
    """Draws overwriting single-line status on TTYs and deduplicated lines on non-TTYs."""

    def __init__(
        self,
        stream: Optional[Any] = None,
        *,
        is_tty: Optional[bool] = None,
        columns: Optional[int] = None,
    ) -> None:
        self._stream = stream if stream is not None else sys.stdout
        self._is_tty = bool(self._stream.isatty()) if is_tty is None else bool(is_tty)
        self._columns = columns
        self._last_non_tty: Optional[str] = None

    def update(self, text: str) -> None:
        line = _format_status_line(text, self._columns)
        if self._is_tty:
            self._stream.write(f"\r\033[2K{line}")
            self._stream.flush()
        elif line != self._last_non_tty:
            self._stream.write(f"{line}\n")
            self._stream.flush()
            self._last_non_tty = line

    def finish(self, text: Optional[str] = None) -> None:
        if self._is_tty:
            if text is None:
                self._stream.write("\r\033[2K")
            else:
                self._stream.write(f"\r\033[2K{_format_status_line(text, self._columns)}\n")
            self._stream.flush()
        elif text is not None:
            line = _format_status_line(text, self._columns)
            self._stream.write(f"{line}\n")
            self._stream.flush()
            self._last_non_tty = line


def _countdown(seconds: float, label: str) -> None:
    if seconds <= 0:
        return
    printer = _StatusLinePrinter()
    remaining = seconds
    while remaining > 0:
        step = min(1.0, remaining)
        printer.update(f"  {label}: {remaining:4.1f}s remaining...")
        time.sleep(step)
        remaining -= step
    printer.finish(f"  {label}: done.")


def capture_sampling_phase(
    spec: PhaseSpec,
    pid: int,
    proc: Optional[subprocess.Popen[bytes]],
    sample_seconds: float,
    sample_interval: float,
    settle_seconds: float,
    has_nvidia_smi: bool,
    wait_for_ready: bool = True,
    *,
    missing_vram_is_zero: bool = False,
) -> Dict[str, Any]:
    print(f"\n[{spec.index}/{len(PHASES)}] {spec.name} — {spec.title}")
    if wait_for_ready:
        print(f"  Action: {spec.instruction}")
        input("  Press [Enter] when ready > ")

    alive, code = _pid_is_alive(pid, proc)
    if not alive:
        raise BaselineError(f"pid {pid} exited before phase '{spec.name}' (exit_code={code})")

    applied_settle = settle_seconds if spec.settle_before_sample else 0.0
    if applied_settle > 0:
        _countdown(applied_settle, "Settling")
        alive, code = _pid_is_alive(pid, proc)
        if not alive:
            raise BaselineError(f"pid {pid} exited while settling for '{spec.name}' (exit_code={code})")

    hz = live_audit.CLK_TCK
    samples: List[Dict[str, Any]] = []
    cpu_prev: Optional[Tuple[int, float]] = None
    starttime: Optional[int] = None
    t0 = time.monotonic()
    deadline = t0 + sample_seconds
    tick = 0
    status_printer = _StatusLinePrinter()
    while True:
        alive, code = _pid_is_alive(pid, proc)
        if not alive:
            status_printer.finish()
            raise BaselineError(f"pid {pid} exited during phase '{spec.name}' (exit_code={code})")
        sample, cpu_prev, starttime = sample_tick(pid, cpu_prev, starttime, hz, has_nvidia_smi)
        samples.append(sample)
        elapsed = time.monotonic() - t0
        rss_str = f"{sample['rss_mb']:.1f}MB" if sample["rss_mb"] is not None else "N/A"
        cpu_str = f"{sample['cpu_pct']:.1f}%" if sample["cpu_pct"] is not None else "--"
        vram_str = f"{sample['vram_mb']:.0f}MB" if sample["vram_mb"] is not None else "N/A"
        status_printer.update(
            f"Sample {min(elapsed, sample_seconds):4.1f}/{sample_seconds:.1f}s "
            f"n={len(samples)} RSS={rss_str} CPU={cpu_str} VRAM={vram_str} "
            f"THR={sample['threads'] or '?'} FD={sample['fds_total'] or '?'}"
        )
        tick += 1
        now = time.monotonic()
        if now >= deadline:
            break
        next_at = t0 + tick * sample_interval
        sleep_for = min(max(0.0, next_at - now), max(0.0, deadline - now))
        if sleep_for > 0:
            time.sleep(sleep_for)
    duration_s = time.monotonic() - t0
    status_printer.finish(f"Sampled {len(samples)} ticks in {duration_s:.1f}s")

    end_smaps, end_fds = collect_phase_end_deep_metrics(pid)
    result = summarize_phase_samples(
        samples=samples,
        end_smaps=end_smaps,
        end_fds=end_fds,
        duration_s=duration_s,
        settle_s=applied_settle,
        missing_vram_is_zero=missing_vram_is_zero,
    )
    print(
        f"  Recorded: RSS avg={result['rss_mb']['avg']} / max={result['rss_mb']['max']} MB, "
        f"PrivDirty end={result['private_dirty_mb']['end']} MB, "
        f"vram={result['vram_mb']['end']} MB, "
        f"heap={result['heap_mb']['end']} MB, anon={result['anon_mb']['end']} MB, "
        f"pw_memfd={result['pipewire_memfd_count']['end']} ({result['pipewire_memfd_mb']['end']} MB), "
        f"nv_fds={result['nvidia_dev_fds']['end']}"
    )
    return result


class PerfControlWriter:
    """Flushed, fsynced JSONL command writer for RATRIX_PERF_CONTROL_FILE."""

    def __init__(self, path: Path) -> None:
        self.path = Path(path)
        self.path.parent.mkdir(parents=True, exist_ok=True)
        self.sent_commands: List[Dict[str, Any]] = []

    def send(self, cmd: str, **params: Any) -> Dict[str, Any]:
        payload: Dict[str, Any] = {"cmd": cmd}
        payload.update(params)
        line = json.dumps(payload, separators=(",", ":")) + "\n"
        with self.path.open("a", encoding="utf-8") as fh:
            fh.write(line)
            fh.flush()
            os.fsync(fh.fileno())
        self.sent_commands.append(payload)
        return payload


@dataclasses.dataclass(frozen=True)
class AutoTargetConfig:
    homeserver_url: str
    username: str
    password: str
    room_id: str
    peer_username: Optional[str] = None
    peer_password: Optional[str] = None


def _matrix_password_login(homeserver_url: str, username: str, password: str) -> Dict[str, str]:
    url = f"{homeserver_url.rstrip('/')}/_matrix/client/v3/login"
    payload = {
        "type": "m.login.password",
        "identifier": {"type": "m.id.user", "user": username},
        "password": password,
    }
    status, resp = local_test_stack.http_json_request(url, method="POST", body=payload)
    if status != 200 or not isinstance(resp, dict) or not resp.get("access_token"):
        raise BaselineError(f"Matrix login failed for {username} at {homeserver_url}: HTTP {status} {resp}")
    return {
        "user_id": str(resp.get("user_id") or username),
        "access_token": str(resp["access_token"]),
    }


def resolve_or_create_external_encrypted_room(
    homeserver_url: str,
    username: str,
    password: str,
    peer_username: Optional[str] = None,
    peer_password: Optional[str] = None,
) -> str:
    """Discover an existing encrypted room (shared with peer if given) or create one via Matrix C-S API."""
    primary = _matrix_password_login(homeserver_url, username, password)
    peer: Optional[Dict[str, str]] = None
    if peer_username and peer_password:
        peer = _matrix_password_login(homeserver_url, peer_username, peer_password)

    joined_url = f"{homeserver_url.rstrip('/')}/_matrix/client/v3/joined_rooms"
    st_p, resp_p = local_test_stack.http_json_request(
        joined_url, method="GET", access_token=primary["access_token"]
    )
    primary_rooms: List[str] = list((resp_p or {}).get("joined_rooms") or []) if st_p == 200 else []

    peer_room_set: Optional[set[str]] = None
    if peer is not None:
        st_b, resp_b = local_test_stack.http_json_request(
            joined_url, method="GET", access_token=peer["access_token"]
        )
        peer_room_set = set((resp_b or {}).get("joined_rooms") or []) if st_b == 200 else set()

    for rid in primary_rooms:
        if peer_room_set is not None and rid not in peer_room_set:
            continue
        try:
            enc_state = local_test_stack.matrix_get_state(
                homeserver_url, primary["access_token"], rid, "m.room.encryption", ""
            )
            if enc_state.get("algorithm"):
                return rid
        except RuntimeError:
            continue

    invite_ids = [peer["user_id"]] if peer is not None else []
    payload = local_test_stack.build_encrypted_test_room_payload(
        invite_ids,
        name="Ratrix Perf Baseline Encrypted",
    )
    try:
        room_id = local_test_stack.matrix_create_room(
            homeserver_url, primary["access_token"], payload
        )
        if peer is not None:
            local_test_stack.matrix_join_room(homeserver_url, peer["access_token"], room_id)
    except RuntimeError as exc:
        raise BaselineError(f"failed to create/join encrypted room on {homeserver_url}: {exc}") from exc
    return room_id


class AutoPerfController:
    """Drives primary and peer Ratrix processes hands-free via RATRIX_PERF_CONTROL_FILE."""

    def __init__(
        self,
        *,
        primary_pid: int,
        primary_proc: Any,
        primary_tailer: PerfStateTailer,
        primary_control: PerfControlWriter,
        target: AutoTargetConfig,
        peer_binary: Optional[str],
        phase_timeout_s: float,
        launch_fn: Callable[..., Tuple[Any, Path]],
        xdg_factory: Callable[[str], Tuple[Path, Dict[str, str]]],
        auto_temp_dirs: List[Path],
        primary_store_dir: Optional[str],
        _clock_fn: Callable[[], float] = time.monotonic,
        _sleep_fn: Callable[[float], None] = time.sleep,
        _is_alive_fn: Callable[[int, Optional[Any]], Tuple[bool, Optional[int]]] = _pid_is_alive,
        _emit_status: bool = True,
    ) -> None:
        self.primary_pid = primary_pid
        self.primary_proc = primary_proc
        self.primary_tailer = primary_tailer
        self.primary_control = primary_control
        self.target = target
        self.peer_binary = peer_binary
        self.phase_timeout_s = float(phase_timeout_s)
        self.launch_fn = launch_fn
        self.xdg_factory = xdg_factory
        self.auto_temp_dirs = auto_temp_dirs
        self.primary_store_dir = primary_store_dir
        self._clock_fn = _clock_fn
        self._sleep_fn = _sleep_fn
        self._is_alive_fn = _is_alive_fn
        self._emit_status = _emit_status

        self.peer_proc: Optional[Any] = None
        self.peer_tailer: Optional[PerfStateTailer] = None
        self.peer_control: Optional[PerfControlWriter] = None
        self._primary_login_sent = False

    def _wait_state(
        self,
        tailer: PerfStateTailer,
        pid: int,
        proc: Any,
        label: str,
        predicate: Callable[[Dict[str, Any]], bool],
        *,
        timeout_s: Optional[float] = None,
        debounce_s: float = 0.0,
        on_retry: Optional[Callable[[], None]] = None,
        retry_interval_s: float = 2.0,
        poll_interval_s: float = AUTO_POLL_INTERVAL_SECS,
    ) -> Dict[str, Any]:
        limit = self.phase_timeout_s if timeout_s is None else float(timeout_s)
        t0 = self._clock_fn()
        stable_since: Optional[float] = None
        last_retry = t0
        printer = _StatusLinePrinter() if self._emit_status else None
        while True:
            tailer.poll()
            alive, code = self._is_alive_fn(pid, proc)
            if not alive:
                if printer is not None:
                    printer.finish(f"[auto] {label}: process exited (code={code})")
                raise BaselineError(
                    f"process {pid} exited while waiting for '{label}' "
                    f"(exit_code={code}, last_state={_format_perf_state_brief(tailer.latest_state)})"
                )
            now = self._clock_fn()
            state = tailer.latest_state
            if state is not None and predicate(state):
                if stable_since is None:
                    stable_since = now
                if (now - stable_since) >= debounce_s:
                    if printer is not None:
                        printer.finish(
                            f"[auto] {label}: ready ({_format_perf_state_brief(state)})"
                        )
                    return state
            else:
                stable_since = None
                if on_retry is not None and (now - last_retry) >= retry_interval_s:
                    on_retry()
                    last_retry = now
            elapsed = now - t0
            if elapsed >= limit:
                if printer is not None:
                    printer.finish(f"[auto] {label}: timed out after {limit:.1f}s")
                raise BaselineError(
                    f"timed out after {limit:.1f}s waiting for '{label}' "
                    f"(last_state={_format_perf_state_brief(state)})"
                )
            if printer is not None:
                printer.update(
                    f"[auto] {label} | {_format_perf_state_brief(state)} | {elapsed:.1f}/{limit:.0f}s"
                )
            self._sleep_fn(poll_interval_s)

    def _primary_state(self) -> Dict[str, Any]:
        self.primary_tailer.poll()
        return self.primary_tailer.latest_state or {}

    def ensure_logged_in(self, *, debounce_s: float = 0.0) -> None:
        st = self._primary_state()
        if st.get("in_tray"):
            self.primary_control.send("show_from_tray")
            self._wait_state(
                self.primary_tailer,
                self.primary_pid,
                self.primary_proc,
                "restore window before login",
                lambda s: not bool(s.get("in_tray")),
            )
            st = self._primary_state()
        if st.get("auth") == "logged_in" and st.get("sync") == "syncing":
            return
        if not self._primary_login_sent and st.get("auth") != "logged_in":
            self.primary_control.send(
                "login",
                homeserver_url=self.target.homeserver_url,
                username=self.target.username,
                password=self.target.password,
            )
            self._primary_login_sent = True
        self._wait_state(
            self.primary_tailer,
            self.primary_pid,
            self.primary_proc,
            "logged_in_idle",
            lambda s: (
                s.get("auth") == "logged_in"
                and s.get("sync") == "syncing"
                and not bool(s.get("in_tray"))
            ),
            debounce_s=debounce_s,
        )

    def ensure_in_call(self, *, debounce_s: float = 0.0) -> None:
        self.ensure_logged_in()
        st = self._primary_state()
        if st.get("call") != "connected":
            self.primary_control.send("join_call", room_id=self.target.room_id)
        self._wait_state(
            self.primary_tailer,
            self.primary_pid,
            self.primary_proc,
            "join_call",
            lambda s: s.get("call") == "connected" and not bool(s.get("in_tray")),
            debounce_s=debounce_s,
        )

    def ensure_idle_call(self) -> None:
        st = self._primary_state()
        if st.get("call") != "idle":
            self.primary_control.send("leave_call")
            self._wait_state(
                self.primary_tailer,
                self.primary_pid,
                self.primary_proc,
                "leave_call",
                lambda s: s.get("call") == "idle" and not bool(s.get("in_tray")),
            )

    def ensure_peer_sharing(self) -> None:
        if self.peer_proc is not None:
            return
        if not self.peer_binary:
            raise BaselineError("--peer-binary is required for remote_share_1080p60 in --auto mode")
        if not self.target.peer_username or not self.target.peer_password:
            raise BaselineError("peer credentials are required for remote_share_1080p60 in --auto mode")
        peer_xdg_root, peer_env = self.xdg_factory("ratrix-perf-peer-xdg-")
        self.auto_temp_dirs.append(peer_xdg_root)
        peer_store_dir = peer_env["RATRIX_STORE_DIR"]
        if self.primary_store_dir and Path(peer_store_dir).resolve() == Path(self.primary_store_dir).resolve():
            raise BaselineError("peer store dir collided with primary store dir")
        peer_state_path = peer_xdg_root / "peer-state.jsonl"
        peer_control_path = peer_xdg_root / "peer-control.jsonl"
        peer_env[PERF_STATE_FILE_ENV] = str(peer_state_path)
        peer_env[PERF_CONTROL_FILE_ENV] = str(peer_control_path)

        peer_proc, _peer_bin = self.launch_fn(
            self.peer_binary,
            None,
            (),
            env_override=peer_env,
        )
        self.peer_proc = peer_proc
        self.peer_tailer = PerfStateTailer(peer_state_path, peer_proc.pid)
        self.peer_control = PerfControlWriter(peer_control_path)

        self._wait_state(
            self.peer_tailer,
            peer_proc.pid,
            peer_proc,
            "peer logged_out",
            lambda s: s.get("auth") == "logged_out",
        )
        self.peer_control.send(
            "login",
            homeserver_url=self.target.homeserver_url,
            username=self.target.peer_username,
            password=self.target.peer_password,
        )
        self._wait_state(
            self.peer_tailer,
            peer_proc.pid,
            peer_proc,
            "peer logged_in",
            lambda s: s.get("auth") == "logged_in" and s.get("sync") == "syncing",
        )
        self.peer_control.send("join_call", room_id=self.target.room_id)
        self._wait_state(
            self.peer_tailer,
            peer_proc.pid,
            peer_proc,
            "peer join_call",
            lambda s: s.get("call") == "connected",
        )
        self.peer_control.send(
            "start_screenshare",
            width=1920,
            height=1080,
            fps=60,
            synthetic=True,
        )
        self._wait_state(
            self.peer_tailer,
            peer_proc.pid,
            peer_proc,
            "peer start_screenshare",
            lambda s: s.get("call") == "connected" and bool(s.get("local_share_active")),
        )

    def teardown_peer(self) -> None:
        if self.peer_proc is None:
            return
        proc = self.peer_proc
        ctrl = self.peer_control
        self.peer_proc = None
        self.peer_tailer = None
        self.peer_control = None
        alive, _ = self._is_alive_fn(proc.pid, proc)
        if alive and ctrl is not None:
            try:
                ctrl.send("stop_screenshare")
                ctrl.send("leave_call")
                ctrl.send("quit")
            except OSError:
                pass
            t0 = self._clock_fn()
            while (self._clock_fn() - t0) < 5.0:
                alive, _ = self._is_alive_fn(proc.pid, proc)
                if not alive:
                    break
                self._sleep_fn(0.05)
        stop_process_gracefully(proc, label="peer Ratrix", timeout_s=5.0)

    def prepare_phase(
        self,
        spec: PhaseSpec,
        completed: set[str],
        skipped: set[str],
    ) -> None:
        name = spec.name
        debounce = AUTO_DEBOUNCE_SECS.get(name, 0.0)
        if name == "logged_out_idle":
            self._wait_state(
                self.primary_tailer,
                self.primary_pid,
                self.primary_proc,
                name,
                lambda s: s.get("auth") == "logged_out" and not bool(s.get("in_tray")),
                debounce_s=debounce,
            )
            return

        if name == "logged_in_idle":
            self.ensure_logged_in(debounce_s=debounce)
            return

        if name == "voice_call_encrypted":
            self.ensure_in_call(debounce_s=debounce)
            return

        if name == "post_voice_call":
            self.ensure_logged_in()
            self.ensure_idle_call()
            return

        if name == "local_share_1080p60":
            self.ensure_in_call()
            self.primary_control.send(
                "start_screenshare",
                width=1920,
                height=1080,
                fps=60,
                synthetic=True,
            )
            self._wait_state(
                self.primary_tailer,
                self.primary_pid,
                self.primary_proc,
                name,
                lambda s: (
                    s.get("call") == "connected"
                    and bool(s.get("local_share_active"))
                    and not bool(s.get("in_tray"))
                ),
                debounce_s=debounce,
            )
            return

        if name == "post_local_share":
            self.ensure_in_call()
            st = self._primary_state()
            if bool(st.get("local_share_active")) or "local_share_1080p60" in completed:
                self.primary_control.send("stop_screenshare")
                self._wait_state(
                    self.primary_tailer,
                    self.primary_pid,
                    self.primary_proc,
                    name,
                    lambda s: (
                        s.get("call") == "connected"
                        and not bool(s.get("local_share_active"))
                        and not bool(s.get("in_tray"))
                    ),
                )
            return

        if name == "remote_share_1080p60":
            self.ensure_in_call()
            self.ensure_peer_sharing()
            self._wait_state(
                self.primary_tailer,
                self.primary_pid,
                self.primary_proc,
                "remote stream available",
                lambda s: (
                    s.get("call") == "connected"
                    and _remote_video_available_count(s) >= 1
                    and not bool(s.get("in_tray"))
                ),
            )
            self.primary_control.send("watch_remote_stream")
            self._wait_state(
                self.primary_tailer,
                self.primary_pid,
                self.primary_proc,
                name,
                lambda s: (
                    s.get("call") == "connected"
                    and _remote_video_watching_count(s) >= 1
                    and not bool(s.get("in_tray"))
                ),
                debounce_s=debounce,
                on_retry=lambda: self.primary_control.send("watch_remote_stream"),
                retry_interval_s=2.0,
            )
            return

        if name == "remote_share_stopped_watching":
            self.ensure_in_call()
            st = self._primary_state()
            if _remote_video_watching_count(st) > 0 or "remote_share_1080p60" in completed:
                self.primary_control.send("stop_watching_remote_stream")
                self._wait_state(
                    self.primary_tailer,
                    self.primary_pid,
                    self.primary_proc,
                    name,
                    lambda s: (
                        s.get("call") == "connected"
                        and _remote_video_watching_count(s) == 0
                        and int(s.get("remote_audio_subscribed_count") or 0) == 0
                        and not bool(s.get("in_tray"))
                    ),
                )
            return

        if name == "post_remote_share":
            self.teardown_peer()
            self.ensure_in_call()
            self._wait_state(
                self.primary_tailer,
                self.primary_pid,
                self.primary_proc,
                name,
                lambda s: (
                    s.get("call") == "connected"
                    and _remote_video_available_count(s) == 0
                    and _remote_video_watching_count(s) == 0
                    and not bool(s.get("in_tray"))
                ),
            )
            return

        if name == "post_full_disconnect":
            self.teardown_peer()
            self.ensure_logged_in()
            self.ensure_idle_call()
            return

        if name == "closed_to_tray":
            self.teardown_peer()
            self.ensure_logged_in()
            self.ensure_idle_call()
            self.primary_control.send("hide_to_tray")
            self._wait_state(
                self.primary_tailer,
                self.primary_pid,
                self.primary_proc,
                name,
                lambda s: (
                    bool(s.get("in_tray"))
                    and s.get("call") == "idle"
                    and not bool(s.get("shutting_down"))
                ),
            )
            return

        if name == "reopened_from_tray":
            st = self._primary_state()
            if bool(st.get("in_tray")) or "closed_to_tray" in completed:
                self.primary_control.send("show_from_tray")
                self._wait_state(
                    self.primary_tailer,
                    self.primary_pid,
                    self.primary_proc,
                    name,
                    lambda s: (
                        not bool(s.get("in_tray"))
                        and s.get("auth") == "logged_in"
                        and s.get("call") == "idle"
                        and not bool(s.get("shutting_down"))
                    ),
                )
            else:
                self.ensure_logged_in()
                self.ensure_idle_call()
            return

    def capture_shutdown(
        self,
        spec: PhaseSpec,
        *,
        budget_ms: float = DEFAULT_SHUTDOWN_BUDGET_MS,
        hard_timeout_ms: float = DEFAULT_SHUTDOWN_HARD_TIMEOUT_MS,
    ) -> Dict[str, Any]:
        self.teardown_peer()
        print(f"\n[{spec.index}/{len(PHASES)}] {spec.name} — {spec.title}")
        alive, exit_code = self._is_alive_fn(self.primary_pid, self.primary_proc)
        if not alive:
            return {
                "status": "completed",
                "trigger": "perf_control",
                "already_exited": True,
                "shutdown_ms": None,
                "exit_code": exit_code,
                "budget_ms": round(float(budget_ms), 2),
                "hung": False,
                "timed_out": False,
                "forced_kill": False,
                "budget_pass": None,
                "sample_count": 0,
                "duration_s": 0.0,
            }

        t0 = self._clock_fn()
        self.primary_control.send("quit")
        wait_limit_ms = max(float(hard_timeout_ms), float(budget_ms) * 3.0)
        timed_out = False
        forced_kill = False
        while True:
            alive, exit_code = self._is_alive_fn(self.primary_pid, self.primary_proc)
            elapsed_ms = (self._clock_fn() - t0) * 1000.0
            if not alive:
                break
            if elapsed_ms >= wait_limit_ms:
                timed_out = True
                if self.primary_proc is not None:
                    try:
                        self.primary_proc.kill()
                        self.primary_proc.wait(timeout=2.0)
                        forced_kill = True
                    except (OSError, subprocess.SubprocessError):
                        pass
                break
            self._sleep_fn(0.01)

        shutdown_ms = round(elapsed_ms, 2)
        hung = timed_out or shutdown_ms > float(budget_ms)
        status_word = "FAIL (HANG)" if hung else "PASS"
        print(
            f"  Shutdown [{status_word}]: {shutdown_ms:.1f} ms "
            f"(budget <= {budget_ms:.0f} ms, trigger=perf_control, exit_code={exit_code})"
        )
        return {
            "status": "completed",
            "trigger": "perf_control",
            "already_exited": False,
            "shutdown_ms": shutdown_ms,
            "exit_code": exit_code,
            "budget_ms": round(float(budget_ms), 2),
            "hung": hung,
            "timed_out": timed_out,
            "forced_kill": forced_kill,
            "budget_pass": not hung,
            "sample_count": 0,
            "duration_s": round(shutdown_ms / 1000.0, 3),
        }


class PerfStateTailer:
    """Incremental JSONL reader for RATRIX_PERF_STATE_FILE scoped to one primary PID."""

    def __init__(self, path: Path, primary_pid: int) -> None:
        self.path = Path(path)
        self.primary_pid = int(primary_pid)
        self.offset = 0
        self.partial = ""
        self.latest_state: Optional[Dict[str, Any]] = None
        self.valid_event_count = 0

    def poll(self) -> List[Dict[str, Any]]:
        try:
            st = self.path.stat()
        except OSError:
            return []
        if st.st_size < self.offset:
            self.offset = 0
            self.partial = ""
        if st.st_size == self.offset:
            return []
        try:
            with self.path.open("rb") as fh:
                fh.seek(self.offset)
                chunk = fh.read()
        except OSError:
            return []
        if not chunk:
            return []
        self.offset += len(chunk)
        text = self.partial + chunk.decode("utf-8", errors="replace")
        if text.endswith("\n"):
            raw_lines = text.split("\n")[:-1]
            self.partial = ""
        else:
            split_lines = text.split("\n")
            raw_lines = split_lines[:-1]
            self.partial = split_lines[-1]

        events: List[Dict[str, Any]] = []
        for line in raw_lines:
            stripped = line.strip()
            if not stripped:
                continue
            try:
                ev = json.loads(stripped)
            except ValueError:
                continue
            if not isinstance(ev, dict):
                continue
            if ev.get("pid") != self.primary_pid:
                continue
            self.latest_state = ev
            self.valid_event_count += 1
            events.append(ev)
        return events


def _remote_video_available_count(state: Dict[str, Any]) -> int:
    if "remote_video_published_count" in state:
        return int(state.get("remote_video_published_count") or 0)
    return int(state.get("remote_video_available_count") or 0)


def _remote_video_watching_count(state: Dict[str, Any]) -> int:
    if "remote_video_attached_count" in state:
        return int(state.get("remote_video_attached_count") or 0)
    return int(state.get("remote_video_watching_count") or 0)


def phase_matches_state(
    phase_name: str,
    state: Dict[str, Any],
    completed: set[str],
) -> bool:
    auth = state.get("auth")
    sync = state.get("sync")
    call = state.get("call")
    encrypted = bool(state.get("active_room_encrypted"))
    local_share = bool(state.get("local_share_active"))
    in_tray = bool(state.get("in_tray"))
    shutting_down = bool(state.get("shutting_down"))
    remote_attached = _remote_video_watching_count(state)
    if phase_name == "app_shutdown":
        return shutting_down
    if phase_name == "closed_to_tray":
        return in_tray and call == "idle" and not shutting_down
    if in_tray:
        return False
    if phase_name == "logged_out_idle":
        return auth == "logged_out"
    if phase_name == "logged_in_idle":
        return auth == "logged_in" and sync == "syncing" and call == "idle"
    if phase_name == "voice_call_encrypted":
        return call == "connected" and encrypted and not local_share and remote_attached == 0
    if phase_name == "post_voice_call":
        return "voice_call_encrypted" in completed and call == "idle"
    if phase_name == "local_share_1080p60":
        return call == "connected" and local_share
    if phase_name == "post_local_share":
        return "local_share_1080p60" in completed and call == "connected" and not local_share
    if phase_name == "remote_share_1080p60":
        return call == "connected" and remote_attached > 0
    if phase_name == "remote_share_stopped_watching":
        rem_pub = _remote_video_available_count(state)
        rem_sub = int(state.get("remote_video_subscribed_count") or 0)
        rem_aud_sub = int(state.get("remote_audio_subscribed_count") or 0)
        return (
            "remote_share_1080p60" in completed
            and call == "connected"
            and rem_pub > 0
            and rem_sub == 0
            and remote_attached == 0
            and rem_aud_sub == 0
        )
    if phase_name == "post_remote_share":
        if "remote_share_stopped_watching" in completed:
            rem_pub = _remote_video_available_count(state)
            return call == "connected" and rem_pub == 0 and remote_attached == 0
        return "remote_share_1080p60" in completed and call == "connected" and remote_attached == 0
    if phase_name == "post_full_disconnect":
        return (
            (
                "post_remote_share" in completed
                or "remote_share_stopped_watching" in completed
                or "remote_share_1080p60" in completed
            )
            and auth == "logged_in"
            and call == "idle"
        )
    if phase_name == "reopened_from_tray":
        return (
            "closed_to_tray" in completed
            and auth == "logged_in"
            and call == "idle"
            and not shutting_down
        )
    return False


def _detect_jumped_future_phase(
    spec_index: int,
    state: Dict[str, Any],
    completed: set[str],
    skipped: set[str],
) -> Optional[str]:
    for cand in PHASES:
        if cand.index <= spec_index or cand.name in skipped or cand.name not in _JUMPABLE_TARGET_PHASES:
            continue
        if phase_matches_state(cand.name, state, completed):
            return cand.name
    return None


def _format_perf_state_brief(state: Optional[Dict[str, Any]]) -> str:
    if not state:
        return "none"
    share = "on" if state.get("local_share_active") else "off"
    if state.get("local_share_active"):
        res = state.get("local_share_res") or "?"
        fps = state.get("local_share_fps")
        share = f"{res}@{fps}" if fps is not None else f"{res}"
    rem_att = _remote_video_watching_count(state)
    tray_part = " tray=on" if state.get("in_tray") else ""
    return (
        f"auth={state.get('auth', '?')} sync={state.get('sync', '?')} "
        f"call={state.get('call', '?')} share={share} rem={rem_att}{tray_part}"
    )


class _TerminalCbreakGuard:
    """Enables cbreak stdin only on a real TTY and always restores termios attributes."""

    def __init__(self) -> None:
        self._fd: Optional[int] = None
        self._saved_attrs: Any = None

    def __enter__(self) -> "_TerminalCbreakGuard":
        if termios is None or tty is None:
            return self
        try:
            if not sys.stdin.isatty():
                return self
            fd = sys.stdin.fileno()
            saved = termios.tcgetattr(fd)
            tty.setcbreak(fd)
            self._fd = fd
            self._saved_attrs = saved
        except (OSError, ValueError, termios.error):
            self._fd = None
            self._saved_attrs = None
        return self

    def __exit__(self, _exc_type: Any, _exc: Any, _tb: Any) -> None:
        if self._fd is not None and self._saved_attrs is not None and termios is not None:
            try:
                termios.tcsetattr(self._fd, termios.TCSADRAIN, self._saved_attrs)
            except (OSError, termios.error):
                pass
        self._fd = None
        self._saved_attrs = None

    def poll_key(self, timeout_s: float = 0.0) -> Optional[str]:
        if self._fd is None:
            return None
        try:
            ready, _, _ = select.select([self._fd], [], [], max(0.0, timeout_s))
            if not ready:
                return None
            data = os.read(self._fd, 1)
            if not data:
                return None
            return data.decode("utf-8", errors="ignore")
        except (OSError, ValueError):
            return None


def wait_for_phase_auto(
    spec: PhaseSpec,
    tailer: PerfStateTailer,
    pid: int,
    proc: Optional[Any],
    completed: set[str],
    skipped: set[str],
    *,
    startup_grace_s: float = AUTO_STARTUP_GRACE_SECS,
    poll_interval_s: float = AUTO_POLL_INTERVAL_SECS,
    debounce_s: Optional[float] = None,
    allow_startup_fallback: bool = False,
    _clock_fn: Callable[[], float] = time.monotonic,
    _sleep_fn: Callable[[float], None] = time.sleep,
    _is_alive_fn: Callable[[int, Optional[Any]], Tuple[bool, Optional[int]]] = _pid_is_alive,
    _key_poll_fn: Optional[Callable[[float], Optional[str]]] = None,
    _emit_status: bool = True,
) -> Tuple[str, Optional[int]]:
    """Wait until `spec` matches stably, or return skip/manual/fallback_manual/exited/jumped."""
    req_debounce = AUTO_DEBOUNCE_SECS.get(spec.name, 0.0) if debounce_s is None else debounce_s
    t0 = _clock_fn()
    stable_since: Optional[float] = None
    jump_candidate: Optional[str] = None
    jump_since: Optional[float] = None
    hint = AUTO_PHASE_HINTS.get(spec.name, spec.instruction)

    status_printer = _StatusLinePrinter() if _emit_status else None

    def _finish_line(msg: str) -> None:
        if status_printer is not None:
            status_printer.finish(msg)

    guard = _TerminalCbreakGuard() if _key_poll_fn is None else contextlib.nullcontext()
    with guard as term:
        poll_key = _key_poll_fn or (term.poll_key if isinstance(term, _TerminalCbreakGuard) else (lambda _t: None))
        while True:
            tailer.poll()
            alive, code = _is_alive_fn(pid, proc)
            if not alive:
                _finish_line(
                    f"[{spec.index}/{len(PHASES)}] {spec.name}: exited (code={code}, "
                    f"{_format_perf_state_brief(tailer.latest_state)})"
                )
                return "exited", code

            now = _clock_fn()
            elapsed = max(0.0, now - t0)
            if allow_startup_fallback and tailer.valid_event_count == 0 and elapsed >= startup_grace_s:
                _finish_line(
                    f"[auto] No state telemetry within {startup_grace_s:.0f}s; falling back to --manual."
                )
                return "fallback_manual", None

            state = tailer.latest_state
            matched = state is not None and phase_matches_state(spec.name, state, completed)
            if matched:
                jump_candidate = None
                jump_since = None
                if stable_since is None:
                    stable_since = now
                stable_for = max(0.0, now - stable_since)
                if stable_for >= req_debounce:
                    _finish_line(
                        f"[{spec.index}/{len(PHASES)}] {spec.name}: detected "
                        f"({_format_perf_state_brief(state)})"
                    )
                    if spec.name == "local_share_1080p60" and state is not None:
                        res = state.get("local_share_res")
                        fps = state.get("local_share_fps")
                        if res != "1080p" or fps != 60:
                            print(
                                f"  [auto] WARN: local share active at {res}@{fps}, "
                                "expected 1080p@60."
                            )
                    return "ready", None
            else:
                stable_since = None
                stable_for = 0.0
                jumped = (
                    _detect_jumped_future_phase(spec.index, state, completed, skipped)
                    if state is not None
                    else None
                )
                if jumped is not None:
                    if jump_candidate != jumped:
                        jump_candidate = jumped
                        jump_since = now
                    elif jump_since is not None and (now - jump_since) >= max(1.0, req_debounce):
                        _finish_line(
                            f"[auto] activity for '{jumped}', skipping '{spec.name}'"
                        )
                        return "jumped", None
                else:
                    jump_candidate = None
                    jump_since = None

            if status_printer is not None:
                debounce_part = f" | {stable_for:.1f}/{req_debounce:.1f}s" if req_debounce > 0 else ""
                status_printer.update(
                    f"[{spec.index}/{len(PHASES)}] {spec.name} | "
                    f"{_format_perf_state_brief(state)} | wait: {hint}"
                    f"{debounce_part} | [s]kip [m]anual"
                )

            ch = poll_key(0.0)
            if ch is not None:
                key = ch.lower()
                if key == "s":
                    _finish_line(f"[{spec.index}/{len(PHASES)}] {spec.name}: skipped by user")
                    return "skip", None
                if key == "m":
                    _finish_line("[auto] Switched to --manual mode by user request.")
                    return "manual", None
            _sleep_fn(poll_interval_s)


def capture_shutdown_phase_auto(
    spec: PhaseSpec,
    tailer: PerfStateTailer,
    pid: int,
    proc: Optional[Any],
    *,
    budget_ms: float = DEFAULT_SHUTDOWN_BUDGET_MS,
    hard_timeout_ms: float = DEFAULT_SHUTDOWN_HARD_TIMEOUT_MS,
    poll_interval_s: float = AUTO_POLL_INTERVAL_SECS,
    _clock_fn: Callable[[], float] = time.monotonic,
    _sleep_fn: Callable[[float], None] = time.sleep,
    _is_alive_fn: Callable[[int, Optional[Any]], Tuple[bool, Optional[int]]] = _pid_is_alive,
    _key_poll_fn: Optional[Callable[[float], Optional[str]]] = None,
    _emit_status: bool = True,
) -> Dict[str, Any]:
    print(f"\n[{spec.index}/{len(PHASES)}] {spec.name} — {spec.title}")
    print("  Waiting for UI quit (shutting_down/exit), or press Enter/'q' for SIGTERM ('m' for manual).")
    trigger = "manual"
    t_wait = _clock_fn()
    t0: Optional[float] = None
    status_printer = _StatusLinePrinter() if _emit_status else None
    guard = _TerminalCbreakGuard() if _key_poll_fn is None else contextlib.nullcontext()
    with guard as term:
        poll_key = _key_poll_fn or (term.poll_key if isinstance(term, _TerminalCbreakGuard) else (lambda _t: None))
        while True:
            tailer.poll()
            alive, exit_code = _is_alive_fn(pid, proc)
            if not alive:
                if status_printer is not None:
                    status_printer.finish()
                if t0 is None:
                    return {
                        "status": "completed",
                        "trigger": "manual",
                        "already_exited": True,
                        "shutdown_ms": None,
                        "exit_code": exit_code,
                        "budget_ms": round(float(budget_ms), 2),
                        "hung": False,
                        "timed_out": False,
                        "forced_kill": False,
                        "budget_pass": None,
                        "sample_count": 0,
                        "duration_s": 0.0,
                    }
                break
            state = tailer.latest_state
            if state is not None and state.get("shutting_down"):
                trigger = "manual"
                t0 = _clock_fn()
                if status_printer is not None:
                    status_printer.finish("Detected shutting_down=true; timing exit...")
                break
            ch = poll_key(0.0)
            if ch is not None:
                if ch in ("\n", "\r") or ch.lower() == "q":
                    trigger = "sigterm"
                    t0 = _clock_fn()
                    try:
                        os.kill(pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
                    if status_printer is not None:
                        status_printer.finish("Sent SIGTERM; timing exit...")
                    break
                if ch.lower() == "m":
                    if status_printer is not None:
                        status_printer.finish()
                    return capture_shutdown_phase(spec, pid, proc, budget_ms=budget_ms, hard_timeout_ms=hard_timeout_ms)
            if status_printer is not None:
                elapsed = max(0.0, _clock_fn() - t_wait)
                status_printer.update(
                    f"[{spec.index}/{len(PHASES)}] app_shutdown | {_format_perf_state_brief(state)} "
                    f"| {elapsed:.0f}s | [Enter/q] TERM [m]anual"
                )
            _sleep_fn(poll_interval_s)

    assert t0 is not None
    wait_limit_ms = max(float(hard_timeout_ms), float(budget_ms) * 3.0)
    if trigger == "manual":
        wait_limit_ms = max(wait_limit_ms, 30000.0)
    timed_out = False
    forced_kill = False
    while True:
        alive, exit_code = _is_alive_fn(pid, proc)
        elapsed_ms = (_clock_fn() - t0) * 1000.0
        if not alive:
            break
        if elapsed_ms >= wait_limit_ms:
            timed_out = True
            if proc is not None:
                try:
                    proc.kill()
                    proc.wait(timeout=2.0)
                    forced_kill = True
                except (OSError, subprocess.SubprocessError):
                    pass
            break
        _sleep_fn(0.01)

    shutdown_ms = round(elapsed_ms, 2)
    hung = timed_out or shutdown_ms > float(budget_ms)
    status_word = "FAIL (HANG)" if hung else "PASS"
    print(
        f"  Shutdown [{status_word}]: {shutdown_ms:.1f} ms "
        f"(budget <= {budget_ms:.0f} ms, trigger={trigger}, exit_code={exit_code})"
    )
    return {
        "status": "completed",
        "trigger": trigger,
        "already_exited": False,
        "shutdown_ms": shutdown_ms,
        "exit_code": exit_code,
        "budget_ms": round(float(budget_ms), 2),
        "hung": hung,
        "timed_out": timed_out,
        "forced_kill": forced_kill,
        "budget_pass": not hung,
        "sample_count": 0,
        "duration_s": round(shutdown_ms / 1000.0, 3),
    }


def capture_shutdown_phase(
    spec: PhaseSpec,
    pid: int,
    proc: Optional[subprocess.Popen[bytes]],
    budget_ms: float = DEFAULT_SHUTDOWN_BUDGET_MS,
    hard_timeout_ms: float = DEFAULT_SHUTDOWN_HARD_TIMEOUT_MS,
) -> Dict[str, Any]:
    print(f"\n[{spec.index}/{len(PHASES)}] {spec.name} — {spec.title}")
    print(f"  Action: {spec.instruction}")
    choice = input("  Press [Enter] for SIGTERM, or type 'manual' then [Enter] > ").strip().lower()
    trigger = "manual" if choice == "manual" else "sigterm"

    alive, exit_code = _pid_is_alive(pid, proc)
    if not alive:
        print(f"  Process {pid} had already exited (exit_code={exit_code}).")
        return {
            "status": "completed",
            "trigger": trigger,
            "already_exited": True,
            "shutdown_ms": None,
            "exit_code": exit_code,
            "budget_ms": round(float(budget_ms), 2),
            "hung": False,
            "timed_out": False,
            "forced_kill": False,
            "budget_pass": None,
            "sample_count": 0,
            "duration_s": 0.0,
        }

    t0 = time.monotonic()
    if trigger == "sigterm":
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    else:
        print("  Waiting for manual quit (close Ratrix now)...")

    wait_limit_ms = max(float(hard_timeout_ms), float(budget_ms) * 3.0)
    if trigger == "manual":
        wait_limit_ms = max(wait_limit_ms, 30000.0)
    timed_out = False
    forced_kill = False
    while True:
        alive, exit_code = _pid_is_alive(pid, proc)
        elapsed_ms = (time.monotonic() - t0) * 1000.0
        if not alive:
            break
        if elapsed_ms >= wait_limit_ms:
            timed_out = True
            if proc is not None:
                try:
                    proc.kill()
                    proc.wait(timeout=2.0)
                    forced_kill = True
                except (OSError, subprocess.SubprocessError):
                    pass
            break
        time.sleep(0.01)

    shutdown_ms = round(elapsed_ms, 2)
    hung = timed_out or shutdown_ms > float(budget_ms)
    status_word = "FAIL (HANG)" if hung else "PASS"
    print(
        f"  Shutdown [{status_word}]: {shutdown_ms:.1f} ms "
        f"(budget <= {budget_ms:.0f} ms, trigger={trigger}, exit_code={exit_code})"
    )
    return {
        "status": "completed",
        "trigger": trigger,
        "already_exited": False,
        "shutdown_ms": shutdown_ms,
        "exit_code": exit_code,
        "budget_ms": round(float(budget_ms), 2),
        "hung": hung,
        "timed_out": timed_out,
        "forced_kill": forced_kill,
        "budget_pass": not hung,
        "sample_count": 0,
        "duration_s": round(shutdown_ms / 1000.0, 3),
    }


# --- comparison & regression diff ----------------------------------------


def _classify_threshold(
    delta: float,
    reg_abs: float,
    warn_abs: float,
    base: Optional[float] = None,
    reg_pct: Optional[float] = None,
    warn_pct: Optional[float] = None,
) -> str:
    pct = None
    if base is not None and base > 0 and reg_pct is not None:
        pct = (delta / base) * 100.0
    if delta > reg_abs or (pct is not None and reg_pct is not None and pct > reg_pct):
        return "REGRESSION"
    if delta > warn_abs or (pct is not None and warn_pct is not None and pct > warn_pct):
        return "WARN"
    return "PASS"


def _classify_and_threshold(
    delta: float,
    reg_abs: float,
    warn_abs: float,
    base: Optional[float] = None,
    reg_pct: Optional[float] = None,
    warn_pct: Optional[float] = None,
) -> str:
    if base is not None and base > 0 and reg_pct is not None and warn_pct is not None:
        pct = (delta / base) * 100.0
        if delta > reg_abs and pct > reg_pct:
            return "REGRESSION"
        if delta > warn_abs and pct > warn_pct:
            return "WARN"
        return "PASS"
    if delta > reg_abs:
        return "REGRESSION"
    if delta > warn_abs:
        return "WARN"
    return "PASS"


def _nested_get(phase: Optional[Dict[str, Any]], metric: str, stat: str) -> Optional[float]:
    if not phase or phase.get("status") != "completed":
        return None
    obj = phase.get(metric)
    if not isinstance(obj, dict):
        return None
    return obj.get(stat)


def _sum_opt(a: Optional[float], b: Optional[float], digits: int = 2) -> Optional[float]:
    if a is None or b is None:
        return None
    return round(float(a) + float(b), digits)


def _phase_heap_plus_anon_mb(phase: Optional[Dict[str, Any]]) -> Optional[float]:
    return _sum_opt(_nested_get(phase, "heap_mb", "end"), _nested_get(phase, "anon_mb", "end"))


def _cpu_thresholds_for_phase(phase_name: str, th: Dict[str, Any]) -> Tuple[float, float]:
    if phase_name in IDLE_CPU_PHASES:
        return float(th["cpu_idle_reg_pp"]), float(th["cpu_idle_warn_pp"])
    if phase_name in POST_SHARE_CPU_PHASES:
        return float(th["cpu_post_share_reg_pp"]), float(th["cpu_post_share_warn_pp"])
    return float(th["cpu_active_reg_pp"]), float(th["cpu_active_warn_pp"])


def compare_reports(
    base: Dict[str, Any],
    current: Dict[str, Any],
    thresholds: Optional[Dict[str, Any]] = None,
) -> Dict[str, Any]:
    th = {**DEFAULT_THRESHOLDS, **(thresholds or {})}
    rows: List[Dict[str, Any]] = []
    base_phases = base.get("phases") or {}
    cur_phases = current.get("phases") or {}

    def add_row(
        section: str,
        metric: str,
        unit: str,
        base_val: Optional[float],
        cur_val: Optional[float],
        status: str,
        note: Optional[str] = None,
    ) -> Dict[str, Any]:
        delta = _sub_opt(base_val, cur_val) if (base_val is not None and cur_val is not None) else None
        pct = None
        if base_val is not None and cur_val is not None and base_val > 0:
            pct = round(((float(cur_val) - float(base_val)) / float(base_val)) * 100.0, 1)
        row: Dict[str, Any] = {
            "section": section,
            "metric": metric,
            "unit": unit,
            "base": base_val,
            "current": cur_val,
            "delta": delta,
            "delta_pct": pct,
            "status": status,
        }
        if note:
            row["note"] = note
        rows.append(row)
        return row

    def _maybe_downgrade_file_cache_rss(
        section_rows: List[Dict[str, Any]],
        b_pss: Optional[float],
        c_pss: Optional[float],
        b_pss_file: Optional[float],
        c_pss_file: Optional[float],
        b_shared_clean: Optional[float] = None,
        c_shared_clean: Optional[float] = None,
        b_file_pmd: Optional[float] = None,
        c_file_pmd: Optional[float] = None,
    ) -> None:
        # Preserve strict RSS regression behavior whenever either report lacks smaps_rollup
        # PSS / Pss_File fields (e.g., legacy v0.4.2.json baselines).
        if b_pss is None or c_pss is None or b_pss_file is None or c_pss_file is None:
            return
        pss_row = next(
            (r for r in section_rows if r["metric"] in ("pss_mb.end", "pss_mb")),
            None,
        )
        pd_row = next(
            (r for r in section_rows if r["metric"] in ("private_dirty_mb.end", "private_dirty_mb")),
            None,
        )
        pss_is_pass = pss_row is not None and pss_row["status"] == "PASS"
        pd_is_pass = pd_row is not None and (
            pd_row["status"] == "PASS"
            or (pd_row["status"] == "INFO" and pd_row.get("note") == "priv-clean-shift")
        )
        shared_clean_delta = (
            float(c_shared_clean) - float(b_shared_clean)
            if (b_shared_clean is not None and c_shared_clean is not None)
            else None
        )
        file_pmd_delta = (
            float(c_file_pmd) - float(b_file_pmd)
            if (b_file_pmd is not None and c_file_pmd is not None)
            else None
        )
        has_shared_fields = shared_clean_delta is not None or file_pmd_delta is not None
        shared_mapping_delta = (
            (shared_clean_delta if shared_clean_delta is not None else 0.0)
            + (file_pmd_delta if file_pmd_delta is not None else 0.0)
        )
        shared_ratio = float(th.get("shared_mapping_rss_ratio", 0.70))
        # Evaluate shared-mapping RSS downgrade strictly against PSS and Private_Dirty in this
        # phase so unrelated FD/memfd/thread regressions never mask shared-mapping noise.
        if has_shared_fields and pss_is_pass and pd_is_pass and shared_mapping_delta > 0:
            for r in section_rows:
                if r["status"] != "REGRESSION" or not r["metric"].startswith("rss_mb"):
                    continue
                if r["delta"] is None or float(r["delta"]) <= 0:
                    continue
                if shared_mapping_delta >= shared_ratio * float(r["delta"]):
                    r["status"] = "INFO"
                    r["note"] = "shared-mapping-noise"

        if not (pss_is_pass and pd_is_pass):
            return
        pss_delta = float(c_pss) - float(b_pss)
        pss_pct = ((pss_delta / float(b_pss)) * 100.0) if float(b_pss) > 0 else 0.0
        pss_reg = pss_delta > float(th["pss_abs_reg_mb"]) and (
            float(b_pss) <= 0 or pss_pct > float(th["pss_pct_reg"])
        )
        if pss_reg:
            return
        pss_file_delta = float(c_pss_file) - float(b_pss_file)
        if pss_file_delta <= 0:
            return
        for r in section_rows:
            if r["status"] != "REGRESSION" or not r["metric"].startswith("rss_mb"):
                continue
            if r["delta"] is None:
                continue
            excess_rss = max(0.0, float(r["delta"]) - float(th["rss_abs_reg_mb"]))
            if pss_file_delta >= excess_rss:
                r["status"] = "WARN"
                r["note"] = "file-cache-only"

    def _maybe_downgrade_private_dirty_clean_shift(
        section_rows: List[Dict[str, Any]],
        b_pd: Optional[float],
        c_pd: Optional[float],
        b_pc: Optional[float],
        c_pc: Optional[float],
    ) -> None:
        if b_pd is None or c_pd is None or b_pc is None or c_pc is None:
            return
        pd_row = next(
            (r for r in section_rows if r["metric"] in ("private_dirty_mb.end", "private_dirty_mb")),
            None,
        )
        if pd_row is None or pd_row["status"] not in ("WARN", "REGRESSION"):
            return
        pss_row = next(
            (r for r in section_rows if r["metric"] in ("pss_mb.end", "pss_mb")),
            None,
        )
        hpa_row = next(
            (r for r in section_rows if r["metric"] == "heap_plus_anon_mb"),
            None,
        )
        if (
            pss_row is None
            or hpa_row is None
            or pss_row["status"] != "PASS"
            or hpa_row["status"] != "PASS"
        ):
            return
        total_priv_delta = (float(c_pd) + float(c_pc)) - (float(b_pd) + float(b_pc))
        if total_priv_delta <= float(th.get("private_total_shift_max_mb", 15.0)):
            pd_row["status"] = "INFO"
            pd_row["note"] = "priv-clean-shift"

    def _maybe_downgrade_allocator_split(section_rows: List[Dict[str, Any]]) -> None:
        hpa_row = next(
            (r for r in section_rows if r["metric"] == "heap_plus_anon_mb"),
            None,
        )
        pd_row = next(
            (r for r in section_rows if r["metric"] in ("private_dirty_mb.end", "private_dirty_mb")),
            None,
        )
        if (
            hpa_row is None
            or pd_row is None
            or hpa_row["status"] != "PASS"
            or pd_row["status"] != "PASS"
        ):
            return
        for r in section_rows:
            if r["metric"] in ("heap_mb.end", "anon_mb.end", "heap_mb", "anon_mb") and r["status"] in (
                "WARN",
                "REGRESSION",
            ):
                r["status"] = "INFO"
                r["note"] = "allocator-split"

    gpu_active_before_tray = False
    for _pre_spec in PHASES:
        if _pre_spec.name == "closed_to_tray":
            break
        _pre_p = cur_phases.get(_pre_spec.name)
        if isinstance(_pre_p, dict) and _pre_p.get("vram_source"):
            gpu_active_before_tray = True
            break
    tray_vram_max_reg_mb = float(th["tray_vram_max_reg_mb"])

    for spec in PHASES:
        bp = base_phases.get(spec.name)
        cp = cur_phases.get(spec.name)
        if not bp or not cp or bp.get("status") != "completed" or cp.get("status") != "completed":
            if cp and cp.get("status") == "completed" and (not bp or bp.get("status") != "completed"):
                if spec.is_shutdown:
                    add_row(
                        spec.name,
                        "shutdown_ms",
                        "ms",
                        None,
                        cp.get("shutdown_ms"),
                        "N/A",
                        note="missing-in-base",
                    )
                else:
                    add_row(
                        spec.name,
                        "rss_mb.end",
                        "MB",
                        None,
                        _nested_get(cp, "rss_mb", "end"),
                        "N/A",
                        note="missing-in-base",
                    )
                    if spec.name == "closed_to_tray" and gpu_active_before_tray:
                        c_vram_max = _nested_get(cp, "vram_mb", "max")
                        if c_vram_max is not None and float(c_vram_max) > tray_vram_max_reg_mb:
                            add_row(
                                spec.name,
                                "vram_mb.max",
                                "MB",
                                None,
                                c_vram_max,
                                "REGRESSION",
                                note="tray-vram-not-released",
                            )
            continue
        if spec.is_shutdown:
            b_ms = bp.get("shutdown_ms")
            c_ms = cp.get("shutdown_ms")
            budget_ms = float(th["shutdown_budget_ms"])
            if cp.get("timed_out") or (c_ms is not None and float(c_ms) > budget_ms):
                st = "REGRESSION"
            elif c_ms is None:
                st = "N/A"
            elif b_ms is not None and (float(c_ms) - float(b_ms)) > float(th["shutdown_warn_delta_ms"]):
                st = "WARN"
            else:
                st = "PASS"
            add_row(spec.name, "shutdown_ms", "ms", b_ms, c_ms, st)
            continue

        cpu_reg, cpu_warn = _cpu_thresholds_for_phase(spec.name, th)
        phase_metrics: List[Tuple[str, str, str, Callable[[float, float], str]]] = [
            (
                "rss_mb", "avg", "MB",
                lambda b, c: _classify_threshold(
                    c - b, th["rss_abs_reg_mb"], th["rss_abs_warn_mb"],
                    base=b, reg_pct=th["rss_pct_reg"], warn_pct=th["rss_pct_warn"],
                ),
            ),
            (
                "rss_mb", "max", "MB",
                lambda b, c: _classify_threshold(
                    c - b, th["rss_abs_reg_mb"], th["rss_abs_warn_mb"],
                    base=b, reg_pct=th["rss_pct_reg"], warn_pct=th["rss_pct_warn"],
                ),
            ),
            (
                "rss_mb", "end", "MB",
                lambda b, c: _classify_threshold(
                    c - b, th["rss_abs_reg_mb"], th["rss_abs_warn_mb"],
                    base=b, reg_pct=th["rss_pct_reg"], warn_pct=th["rss_pct_warn"],
                ),
            ),
            (
                "private_dirty_mb", "end", "MB",
                lambda b, c: _classify_threshold(
                    c - b, th["private_dirty_abs_reg_mb"], th["private_dirty_abs_warn_mb"],
                    base=b, reg_pct=th["private_dirty_pct_reg"], warn_pct=th["private_dirty_pct_warn"],
                ),
            ),
            (
                "heap_mb", "end", "MB",
                lambda b, c: _classify_threshold(c - b, th["heap_abs_reg_mb"], th["heap_abs_warn_mb"]),
            ),
            (
                "anon_mb", "end", "MB",
                lambda b, c: _classify_threshold(c - b, th["anon_abs_reg_mb"], th["anon_abs_warn_mb"]),
            ),
            (
                "vram_mb", "max", "MB",
                lambda b, c: _classify_threshold(c - b, th["vram_abs_reg_mb"], th["vram_abs_warn_mb"]),
            ),
            (
                "threads", "end", "",
                lambda b, c: _classify_threshold(c - b, th["threads_reg"], th["threads_warn"]),
            ),
            (
                "fds_total", "end", "",
                lambda b, c: _classify_threshold(c - b, th["fds_reg"], th["fds_warn"]),
            ),
            (
                "pipewire_memfd_count", "end", "",
                lambda b, c: _classify_threshold(
                    c - b, th["pipewire_memfd_count_reg"], th["pipewire_memfd_count_warn"]
                ),
            ),
            (
                "pipewire_memfd_mb", "end", "MB",
                lambda b, c: _classify_threshold(
                    c - b, th["pipewire_memfd_mb_reg"], th["pipewire_memfd_mb_warn"]
                ),
            ),
            (
                "nvidia_dev_fds", "end", "",
                lambda b, c: _classify_threshold(c - b, th["nvidia_dev_fds_reg"], th["nvidia_dev_fds_warn"]),
            ),
            (
                "cpu_pct", "avg", "%",
                lambda b, c, r=cpu_reg, w=cpu_warn: _classify_threshold(c - b, r, w),
            ),
        ]
        phase_rows: List[Dict[str, Any]] = []
        for metric_key, stat, unit, classifier in phase_metrics:
            bv = _nested_get(bp, metric_key, stat)
            cv = _nested_get(cp, metric_key, stat)
            note: Optional[str] = None
            if (
                spec.name == "closed_to_tray"
                and metric_key == "vram_mb"
                and stat == "max"
                and gpu_active_before_tray
                and cv is not None
                and float(cv) > tray_vram_max_reg_mb
            ):
                st = "REGRESSION"
                note = "tray-vram-not-released"
            elif bv is None or cv is None:
                st = "N/A"
            else:
                st = classifier(float(bv), float(cv))
            phase_rows.append(add_row(spec.name, f"{metric_key}.{stat}", unit, bv, cv, st, note=note))

        # Promoted gated memory metrics (AND semantics for abs + pct).
        b_pss_end = _nested_get(bp, "pss_mb", "end")
        c_pss_end = _nested_get(cp, "pss_mb", "end")
        pss_st = (
            "N/A"
            if (b_pss_end is None or c_pss_end is None)
            else _classify_and_threshold(
                float(c_pss_end) - float(b_pss_end),
                float(th["pss_abs_reg_mb"]),
                float(th["pss_abs_warn_mb"]),
                base=float(b_pss_end),
                reg_pct=float(th["pss_pct_reg"]),
                warn_pct=float(th["pss_pct_warn"]),
            )
        )
        phase_rows.append(add_row(spec.name, "pss_mb.end", "MB", b_pss_end, c_pss_end, pss_st))

        b_hpa = _phase_heap_plus_anon_mb(bp)
        c_hpa = _phase_heap_plus_anon_mb(cp)
        hpa_st = (
            "N/A"
            if (b_hpa is None or c_hpa is None)
            else _classify_and_threshold(
                float(c_hpa) - float(b_hpa),
                float(th["heap_plus_anon_abs_reg_mb"]),
                float(th["heap_plus_anon_abs_warn_mb"]),
                base=float(b_hpa),
                reg_pct=float(th["heap_plus_anon_pct_reg"]),
                warn_pct=float(th["heap_plus_anon_pct_warn"]),
            )
        )
        phase_rows.append(add_row(spec.name, "heap_plus_anon_mb", "MB", b_hpa, c_hpa, hpa_st))

        _maybe_downgrade_private_dirty_clean_shift(
            phase_rows,
            _nested_get(bp, "private_dirty_mb", "end"),
            _nested_get(cp, "private_dirty_mb", "end"),
            _nested_get(bp, "private_clean_mb", "end"),
            _nested_get(cp, "private_clean_mb", "end"),
        )
        _maybe_downgrade_file_cache_rss(
            phase_rows,
            b_pss_end,
            c_pss_end,
            _nested_get(bp, "pss_file_mb", "end"),
            _nested_get(cp, "pss_file_mb", "end"),
            _nested_get(bp, "shared_clean_mb", "end"),
            _nested_get(cp, "shared_clean_mb", "end"),
            _nested_get(bp, "file_pmd_mapped_mb", "end"),
            _nested_get(cp, "file_pmd_mapped_mb", "end"),
        )
        _maybe_downgrade_allocator_split(phase_rows)

        # Informational smaps_rollup diagnostic rows (never trigger WARN/REGRESSION).
        for info_key in SMAPS_ROLLUP_EXTRA_KEYS:
            if info_key == "pss_mb":
                continue
            bv = _nested_get(bp, info_key, "end")
            cv = _nested_get(cp, info_key, "end")
            add_row(
                spec.name,
                f"{info_key}.end",
                "MB",
                bv,
                cv,
                "N/A" if (bv is None or cv is None) else "INFO",
            )
        # Informational Private_Dirty sub-bucket rows (optional on older baselines).
        for dirty_key in DIRTY_BUCKET_KEYS:
            bv = _nested_get(bp, dirty_key, "end")
            cv = _nested_get(cp, dirty_key, "end")
            add_row(
                spec.name,
                f"{dirty_key}.end",
                "MB",
                bv,
                cv,
                "N/A" if (bv is None or cv is None) else "INFO",
            )

    base_deltas = base.get("recovery_deltas") or {}
    cur_deltas = current.get("recovery_deltas") or {}
    delta_specs: List[Tuple[str, str, str, str]] = [
        ("rss_mb", "MB", "rss_abs_reg_mb", "rss_abs_warn_mb"),
        ("private_dirty_mb", "MB", "private_dirty_abs_reg_mb", "private_dirty_abs_warn_mb"),
        ("heap_mb", "MB", "heap_abs_reg_mb", "heap_abs_warn_mb"),
        ("anon_mb", "MB", "anon_abs_reg_mb", "anon_abs_warn_mb"),
        ("vram_mb", "MB", "vram_abs_reg_mb", "vram_abs_warn_mb"),
        ("threads", "", "threads_reg", "threads_warn"),
        ("fds_total", "", "fds_reg", "fds_warn"),
        ("pipewire_memfd_count", "", "pipewire_memfd_count_reg", "pipewire_memfd_count_warn"),
        ("pipewire_memfd_mb", "MB", "pipewire_memfd_mb_reg", "pipewire_memfd_mb_warn"),
        ("nvidia_dev_fds", "", "nvidia_dev_fds_reg", "nvidia_dev_fds_warn"),
    ]
    for delta_name, _from, _to in RECOVERY_DELTA_SPECS:
        bd = base_deltas.get(delta_name)
        cd = cur_deltas.get(delta_name)
        if not isinstance(bd, dict) or not isinstance(cd, dict):
            continue
        delta_rows: List[Dict[str, Any]] = []
        for key, unit, reg_k, warn_k in delta_specs:
            bv = bd.get(key)
            cv = cd.get(key)
            if bv is None or cv is None:
                st = "N/A"
            else:
                st = _classify_threshold(float(cv) - float(bv), float(th[reg_k]), float(th[warn_k]))
            delta_rows.append(add_row(f"delta:{delta_name}", key, unit, bv, cv, st))
        # Promoted gated memory metrics on recovery deltas.
        b_pss_d = bd.get("pss_mb")
        c_pss_d = cd.get("pss_mb")
        pss_d_st = (
            "N/A"
            if (b_pss_d is None or c_pss_d is None)
            else _classify_and_threshold(
                float(c_pss_d) - float(b_pss_d),
                float(th["pss_abs_reg_mb"]),
                float(th["pss_abs_warn_mb"]),
                base=float(b_pss_d),
                reg_pct=float(th["pss_pct_reg"]),
                warn_pct=float(th["pss_pct_warn"]),
            )
        )
        delta_rows.append(add_row(f"delta:{delta_name}", "pss_mb", "MB", b_pss_d, c_pss_d, pss_d_st))

        b_hpa = _sum_opt(bd.get("heap_mb"), bd.get("anon_mb"))
        c_hpa = _sum_opt(cd.get("heap_mb"), cd.get("anon_mb"))
        hpa_d_st = (
            "N/A"
            if (b_hpa is None or c_hpa is None)
            else _classify_and_threshold(
                float(c_hpa) - float(b_hpa),
                float(th["heap_plus_anon_abs_reg_mb"]),
                float(th["heap_plus_anon_abs_warn_mb"]),
                base=float(b_hpa),
                reg_pct=float(th["heap_plus_anon_pct_reg"]),
                warn_pct=float(th["heap_plus_anon_pct_warn"]),
            )
        )
        delta_rows.append(add_row(f"delta:{delta_name}", "heap_plus_anon_mb", "MB", b_hpa, c_hpa, hpa_d_st))

        _maybe_downgrade_file_cache_rss(
            delta_rows,
            b_pss_d,
            c_pss_d,
            bd.get("pss_file_mb"),
            cd.get("pss_file_mb"),
            bd.get("shared_clean_mb"),
            cd.get("shared_clean_mb"),
            bd.get("file_pmd_mapped_mb"),
            cd.get("file_pmd_mapped_mb"),
        )
        _maybe_downgrade_allocator_split(delta_rows)

        for info_key in SMAPS_ROLLUP_EXTRA_KEYS:
            if info_key == "pss_mb":
                continue
            bv = bd.get(info_key)
            cv = cd.get(info_key)
            add_row(
                f"delta:{delta_name}",
                info_key,
                "MB",
                bv,
                cv,
                "N/A" if (bv is None or cv is None) else "INFO",
            )

    regressions = [r for r in rows if r["status"] == "REGRESSION"]
    warnings = [r for r in rows if r["status"] == "WARN"]
    overall = "REGRESSION" if regressions else ("WARN" if warnings else "PASS")
    return {
        "base_version": base.get("provenance", {}).get("version", "base"),
        "current_version": current.get("provenance", {}).get("version", "current"),
        "overall": overall,
        "regression_count": len(regressions),
        "warn_count": len(warnings),
        "thresholds": th,
        "rows": rows,
    }


def _fmt_metric_val(value: Optional[float], unit: str) -> str:
    if value is None:
        return "N/A"
    if unit == "":
        return f"{int(round(value))}" if float(value).is_integer() else f"{value:.2f}"
    if unit == "ms":
        return f"{value:.1f} ms"
    return f"{value:.2f} {unit}"


def _fmt_delta_val(delta: Optional[float], pct: Optional[float], unit: str) -> str:
    if delta is None:
        return "N/A"
    if unit == "":
        base = f"{int(round(delta)):+d}" if float(delta).is_integer() else f"{delta:+.2f}"
    elif unit == "ms":
        base = f"{delta:+.1f} ms"
    else:
        base = f"{delta:+.2f} {unit}"
    if pct is not None:
        return f"{base} ({pct:+.1f}%)"
    return base


def format_comparison_markdown(diff: Dict[str, Any]) -> str:
    lines = [
        f"## Comparison: {diff['base_version']} -> {diff['current_version']}",
        "",
        f"Overall: **{diff['overall']}** "
        f"(regressions={diff['regression_count']}, warnings={diff['warn_count']})",
        "",
        "| Section | Metric | Base | Current | Delta | Status |",
        "| --- | --- | ---: | ---: | ---: | --- |",
    ]
    for r in diff["rows"]:
        status_text = f"{r['status']} ({r['note']})" if r.get("note") else r["status"]
        lines.append(
            f"| `{r['section']}` | `{r['metric']}` "
            f"| {_fmt_metric_val(r['base'], r['unit'])} "
            f"| {_fmt_metric_val(r['current'], r['unit'])} "
            f"| {_fmt_delta_val(r['delta'], r['delta_pct'], r['unit'])} "
            f"| {status_text} |"
        )
    th = diff["thresholds"]
    lines.extend([
        "",
        "Default regression thresholds: "
        f"RSS `> +{th['rss_pct_reg']:.0f}%` or `> +{th['rss_abs_reg_mb']:.0f} MB` "
        "(downgraded to `INFO` as `shared-mapping-noise` when `shared_clean_mb` + `file_pmd_mapped_mb` "
        f"delta >= {th['shared_mapping_rss_ratio'] * 100:.0f}% of RSS delta while `pss_mb` and `private_dirty_mb` are `PASS`), "
        f"PSS `> +{th['pss_pct_reg']:.0f}%` and `> +{th['pss_abs_reg_mb']:.0f} MB` "
        f"(WARN `> +{th['pss_pct_warn']:.0f}%` and `> +{th['pss_abs_warn_mb']:.0f} MB`), "
        f"`heap_plus_anon_mb` `> +{th['heap_plus_anon_pct_reg']:.0f}%` and `> +{th['heap_plus_anon_abs_reg_mb']:.0f} MB` "
        f"(WARN `> +{th['heap_plus_anon_pct_warn']:.0f}%` and `> +{th['heap_plus_anon_abs_warn_mb']:.0f} MB`), "
        f"Private_Dirty `> +{th['private_dirty_abs_reg_mb']:.0f} MB` (or `> +{th['private_dirty_pct_reg']:.0f}%` on phases; "
        "downgraded to `INFO` as `priv-clean-shift` when `pss_mb` and `heap_plus_anon_mb` are `PASS` and "
        f"`private_dirty_mb + private_clean_mb` delta `<= +{th['private_total_shift_max_mb']:.0f} MB`), "
        f"VRAM `> +{th['vram_abs_reg_mb']:.0f} MB` (tray teardown `closed_to_tray` `vram_mb.max > {th['tray_vram_max_reg_mb']:.1f} MB` -> `REGRESSION`), "
        f"Threads `> +{th['threads_reg']}`, "
        f"Idle CPU `> +{th['cpu_idle_reg_pp']:.1f}%`, "
        f"Shutdown `> {th['shutdown_budget_ms']:.0f} ms`. "
        "Remaining `INFO` rows (`smaps_rollup` sub-fields) are informational only "
        "and show `N/A` when absent in older baselines.",
    ])
    return "\n".join(lines) + "\n"


def format_report_markdown(
    report: Dict[str, Any],
    comparison: Optional[Dict[str, Any]] = None,
) -> str:
    prov = report.get("provenance") or {}
    phases = report.get("phases") or {}
    deltas = report.get("recovery_deltas") or {}
    shutdown_check = report.get("shutdown_check") or {}

    lines = [
        f"# Ratrix Performance Baseline — {prov.get('version', 'unknown')}",
        "",
        "## Provenance & Environment",
        "",
        f"- **Version:** `{prov.get('version', 'unknown')}`",
        f"- **Git Commit:** `{prov.get('git_commit') or 'N/A'}` (dirty: `{prov.get('git_dirty')}`)",
        f"- **Timestamp (UTC):** `{prov.get('timestamp_utc', 'N/A')}`",
        f"- **Mode:** `{prov.get('mode', 'N/A')}`",
        f"- **Binary:** `{prov.get('binary_path') or 'N/A'}` "
        f"({prov.get('binary_size_mb') if prov.get('binary_size_mb') is not None else 'N/A'} MB, "
        f"sha256: `{prov.get('binary_sha256') or 'N/A'}`)",
        f"- **Compiled Encoders:** NVENC=`{prov.get('nvenc_compiled')}`, VA-API=`{prov.get('vaapi_compiled')}`",
        f"- **OS / Kernel:** `{prov.get('os', 'N/A')}` / `{prov.get('kernel', 'N/A')}`",
        f"- **CPU:** `{prov.get('cpu', 'N/A')}`",
        f"- **GPU / Driver:** `{prov.get('gpu') or 'N/A'}` / `{prov.get('driver_version') or 'N/A'}`",
        f"- **Session:** `{prov.get('session_type', 'unknown')}`",
        f"- **Local Stack / Same-Host Peer:** `local_stack={bool(prov.get('local_stack', False))}`, "
        f"`peer_on_same_host={bool(prov.get('peer_on_same_host', False))}`",
        "",
        "## Phase Summary",
        "",
        "| # | Phase | RSS avg/p95/max/end (MB) | PrivDirty end (MB) | Heap/Anon (MB) | VRAM avg/max (MB) | Threads end/max | FDs end/max | PW memfd (cnt/MB) | NV FDs | CPU avg/max (%) |",
        "| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    for spec in PHASES:
        p = phases.get(spec.name)
        if spec.is_shutdown:
            continue
        if not p or p.get("status") != "completed":
            lines.append(f"| {spec.index} | `{spec.name}` | skipped | - | - | - | - | - | - | - | - |")
            continue
        rss = p.get("rss_mb") or {}
        pd = p.get("private_dirty_mb") or {}
        heap = (p.get("heap_mb") or {}).get("end")
        anon = (p.get("anon_mb") or {}).get("end")
        vram = p.get("vram_mb") if isinstance(p.get("vram_mb"), dict) else {}
        thr = p.get("threads") or {}
        fds = p.get("fds_total") or {}
        pw_cnt = (p.get("pipewire_memfd_count") or {}).get("end")
        pw_mb = (p.get("pipewire_memfd_mb") or {}).get("end")
        nv_fds = (p.get("nvidia_dev_fds") or {}).get("end")
        cpu = p.get("cpu_pct") or {}

        def n(v: Optional[float], d: int = 1) -> str:
            return "N/A" if v is None else f"{v:.{d}f}"

        def ni(v: Optional[int]) -> str:
            return "N/A" if v is None else str(v)

        lines.append(
            f"| {spec.index} | `{spec.name}` "
            f"| {n(rss.get('avg'))}/{n(rss.get('p95'))}/{n(rss.get('max'))}/{n(rss.get('end'))} "
            f"| {n(pd.get('end'))} "
            f"| {n(heap)}/{n(anon)} "
            f"| {n(vram.get('avg'), 0)}/{n(vram.get('max'), 0)} "
            f"| {ni(thr.get('end'))}/{ni(thr.get('max'))} "
            f"| {ni(fds.get('end'))}/{ni(fds.get('max'))} "
            f"| {ni(pw_cnt)}/{n(pw_mb)} "
            f"| {ni(nv_fds)} "
            f"| {n(cpu.get('avg'), 2)}/{n(cpu.get('max'), 2)} |"
        )

    lines.extend([
        "",
        "## Recovery & Leak Deltas",
        "",
        "| Check | RSS (MB) | PrivDirty (MB) | Heap (MB) | Anon (MB) | VRAM (MB) | Threads | FDs | PW memfd (cnt/MB) |",
        "| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ])
    for delta_name, _from, _to in RECOVERY_DELTA_SPECS:
        d = deltas.get(delta_name)
        if not isinstance(d, dict):
            lines.append(f"| `{delta_name}` | skipped | - | - | - | - | - | - | - |")
            continue

        def sd(v: Optional[float], digits: int = 2) -> str:
            return "N/A" if v is None else f"{v:+.{digits}f}"

        def si(v: Optional[int]) -> str:
            return "N/A" if v is None else f"{v:+d}"

        lines.append(
            f"| `{delta_name}` "
            f"| {sd(d.get('rss_mb'))} "
            f"| {sd(d.get('private_dirty_mb'))} "
            f"| {sd(d.get('heap_mb'))} "
            f"| {sd(d.get('anon_mb'))} "
            f"| {sd(d.get('vram_mb'), 1)} "
            f"| {si(d.get('threads'))} "
            f"| {si(d.get('fds_total'))} "
            f"| {si(d.get('pipewire_memfd_count'))}/{sd(d.get('pipewire_memfd_mb'))} |"
        )

    lines.extend([
        "",
        "## `smaps_rollup` & Diagnostic Breakdown (Informational)",
        "",
        "| # | Phase | PSS avg/max/end (MB) | PrivClean (MB) | SharedClean (MB) | PssFile (MB) | FilePmdMapped (MB) | AnonHugePages (MB) | heap_plus_anon_mb (MB) |",
        "| ---: | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ])
    for spec in PHASES:
        p = phases.get(spec.name)
        if spec.is_shutdown:
            continue
        if not p or p.get("status") != "completed":
            lines.append(f"| {spec.index} | `{spec.name}` | skipped | - | - | - | - | - | - |")
            continue

        def rn(v: Optional[float]) -> str:
            return "N/A" if v is None else f"{v:.2f}"

        pss = p.get("pss_mb") if isinstance(p.get("pss_mb"), dict) else {}
        pc_end = _nested_get(p, "private_clean_mb", "end")
        sc_end = _nested_get(p, "shared_clean_mb", "end")
        pf_end = _nested_get(p, "pss_file_mb", "end")
        fpm_end = _nested_get(p, "file_pmd_mapped_mb", "end")
        ahp_end = _nested_get(p, "anon_huge_pages_mb", "end")
        hpa = _phase_heap_plus_anon_mb(p)
        lines.append(
            f"| {spec.index} | `{spec.name}` "
            f"| {rn(pss.get('avg'))}/{rn(pss.get('max'))}/{rn(pss.get('end'))} "
            f"| {rn(pc_end)} | {rn(sc_end)} | {rn(pf_end)} "
            f"| {rn(fpm_end)} | {rn(ahp_end)} | {rn(hpa)} |"
        )

    lines.extend([
        "",
        "## `Private_Dirty` Sub-Buckets (Informational, MiB at phase end)",
        "",
        "| # | Phase | gpu_drm | memfd_shm | shared_lib | stack | binary_other |",
        "| ---: | --- | ---: | ---: | ---: | ---: | ---: |",
    ])
    for spec in PHASES:
        p = phases.get(spec.name)
        if spec.is_shutdown:
            continue
        if not p or p.get("status") != "completed":
            lines.append(f"| {spec.index} | `{spec.name}` | skipped | - | - | - | - |")
            continue

        def dn(v: Optional[float]) -> str:
            return "N/A" if v is None else f"{v:.2f}"

        lines.append(
            f"| {spec.index} | `{spec.name}` "
            + " ".join(f"| {dn(_nested_get(p, k, 'end'))}" for k in DIRTY_BUCKET_KEYS)
            + " |"
        )

    lines.extend([
        "",
        "## Shutdown Check",
        "",
        f"- **Status:** `{shutdown_check.get('status', 'SKIPPED')}` "
        f"(shutdown_ms=`{shutdown_check.get('shutdown_ms')}`, "
        f"budget_ms=`{shutdown_check.get('budget_ms', DEFAULT_SHUTDOWN_BUDGET_MS)}`, "
        f"hung=`{shutdown_check.get('hung', False)}`)",
    ])
    shutdown_phase = phases.get("app_shutdown")
    if isinstance(shutdown_phase, dict) and shutdown_phase.get("status") == "completed":
        lines.append(
            f"- **Trigger / Exit Code:** `{shutdown_phase.get('trigger')}` / `{shutdown_phase.get('exit_code')}`"
        )

    if comparison is not None:
        lines.extend(["", format_comparison_markdown(comparison).rstrip()])

    return "\n".join(lines) + "\n"


# --- history generator ----------------------------------------------------


def _version_sort_key(report: Dict[str, Any], path: Path) -> Tuple[Any, ...]:
    prov = report.get("provenance") or {}
    ver = str(prov.get("version") or path.stem)
    m = re.match(r"^v?(\d+)\.(\d+)\.(\d+)(?:-([A-Za-z0-9._-]+))?", ver)
    if m:
        major, minor, patch = int(m.group(1)), int(m.group(2)), int(m.group(3))
        pre = m.group(4) or ""
        # Release (no pre-release suffix) sorts after pre-releases of the same version.
        pre_rank = 1 if pre == "" else 0
        return (0, major, minor, patch, pre_rank, pre, str(prov.get("timestamp_utc") or ""), path.name)
    return (1, 0, 0, 0, 0, ver, str(prov.get("timestamp_utc") or ""), path.name)


def generate_history_markdown(baselines_dir: Path) -> str:
    entries: List[Tuple[Path, Dict[str, Any]]] = []
    if baselines_dir.is_dir():
        for json_path in sorted(baselines_dir.glob("*.json")):
            try:
                rep = load_report(json_path)
            except BaselineError as exc:
                print(f"[perf_baseline] skipping {json_path}: {exc}", file=sys.stderr)
                continue
            entries.append((json_path, rep))

    entries.sort(key=lambda item: _version_sort_key(item[1], item[0]))

    lines = [
        "# Ratrix Performance History",
        "",
        "Generated automatically by `scripts/perf_baseline.py --update-history`.",
        "",
        "| Version | Date (UTC) | Logged-out RSS | Idle RSS | Idle PrivDirty | Idle CPU% | Idle VRAM | Idle Threads | Voice RSS | Local 1080p60 Peak | Remote 1080p60 Peak | Post-Disc ΔRSS | Shutdown ms |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |",
    ]

    if not entries:
        lines.append("| _none_ | - | - | - | - | - | - | - | - | - | - | - | - |")
    else:
        for json_path, rep in entries:
            prov = rep.get("provenance") or {}
            phases = rep.get("phases") or {}
            deltas = rep.get("recovery_deltas") or {}
            sc = rep.get("shutdown_check") or {}

            def cell(val: Optional[float], unit: str = "", digits: int = 1, signed: bool = False) -> str:
                if val is None:
                    return "N/A"
                fmt = f"{val:+.{digits}f}" if signed else f"{val:.{digits}f}"
                return f"{fmt}{unit}"

            def p_val(phase_name: str, key: str, stat: str) -> Optional[float]:
                return _nested_get(phases.get(phase_name), key, stat)

            ts = str(prov.get("timestamp_utc") or "N/A")[:10]
            version = str(prov.get("version") or json_path.stem)
            disc_delta = (deltas.get("post_full_disconnect_vs_idle_delta") or {}).get("rss_mb")
            sd_ms = sc.get("shutdown_ms")
            if sd_ms is None:
                sd_cell = "N/A"
            else:
                sd_cell = f"{sd_ms:.0f} ms" + (" (FAIL)" if sc.get("hung") else "")

            lines.append(
                f"| `{version}` | {ts} "
                f"| {cell(p_val('logged_out_idle', 'rss_mb', 'avg'), ' MB')} "
                f"| {cell(p_val('logged_in_idle', 'rss_mb', 'avg'), ' MB')} "
                f"| {cell(p_val('logged_in_idle', 'private_dirty_mb', 'end'), ' MB')} "
                f"| {cell(p_val('logged_in_idle', 'cpu_pct', 'avg'), '%', 2)} "
                f"| {cell(p_val('logged_in_idle', 'vram_mb', 'avg'), ' MB', 0)} "
                f"| {cell(p_val('logged_in_idle', 'threads', 'end'), '', 0)} "
                f"| {cell(p_val('voice_call_encrypted', 'rss_mb', 'avg'), ' MB')} "
                f"| {cell(p_val('local_share_1080p60', 'rss_mb', 'max'), ' MB')} "
                f"| {cell(p_val('remote_share_1080p60', 'rss_mb', 'max'), ' MB')} "
                f"| {cell(disc_delta, ' MB', 1, signed=True)} "
                f"| {sd_cell} |"
            )

        lines.extend([
            "",
            "## Build & Environment Notes",
            "",
            "| Version | Commit | Binary (MB) | NVENC / VA-API | GPU | Driver | Session |",
            "| --- | --- | ---: | --- | --- | --- | --- |",
        ])
        for json_path, rep in entries:
            prov = rep.get("provenance") or {}
            version = str(prov.get("version") or json_path.stem)
            commit = str(prov.get("git_commit") or "N/A")
            if prov.get("git_dirty"):
                commit += "*"
            bsize = f"{prov['binary_size_mb']:.2f}" if prov.get("binary_size_mb") is not None else "N/A"
            enc = f"{prov.get('nvenc_compiled')}/{prov.get('vaapi_compiled')}"
            lines.append(
                f"| `{version}` | `{commit}` | {bsize} | `{enc}` "
                f"| {prov.get('gpu') or 'N/A'} | {prov.get('driver_version') or 'N/A'} "
                f"| {prov.get('session_type') or 'unknown'} |"
            )

    return "\n".join(lines) + "\n"


def update_history(baselines_dir: Path, history_out: Optional[Path] = None) -> Path:
    target = history_out if history_out is not None else baselines_dir.parent / "HISTORY.md"
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(generate_history_markdown(baselines_dir), encoding="utf-8")
    return target


# --- CLI & runner ---------------------------------------------------------


def _positive_float(text: str) -> float:
    try:
        value = float(text)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("must be a number") from exc
    if not 0 < value < float("inf"):
        raise argparse.ArgumentTypeError("must be positive and finite")
    return value


def _nonneg_float(text: str) -> float:
    try:
        value = float(text)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("must be a number") from exc
    if not 0 <= value < float("inf"):
        raise argparse.ArgumentTypeError("must be non-negative and finite")
    return value


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--attach", type=int, metavar="PID", help="attach to an already-running Ratrix PID")
    mode.add_argument("--launch", metavar="BINARY", help="launch Ratrix binary (e.g. target/release/ratrix)")
    mode.add_argument(
        "--diff",
        nargs=2,
        metavar=("BASE_JSON", "TARGET_JSON"),
        help="standalone comparison of two baseline JSON files",
    )
    mode.add_argument("--self-test", action="store_true", help="run offline deterministic self-tests")

    parser.add_argument("--store-dir", help="set RATRIX_STORE_DIR when using --launch")
    parser.add_argument(
        "--auto",
        action="store_true",
        help="run 100%% hands-free baseline capture via RATRIX_PERF_CONTROL_FILE (auto-enables --local-stack unless --server is provided)",
    )
    parser.add_argument(
        "--server",
        metavar="URL",
        help="explicit Matrix homeserver URL for --auto mode (omit to use --local-stack)",
    )
    parser.add_argument(
        "--username",
        metavar="USER",
        help="primary Matrix username for --auto --server",
    )
    parser.add_argument(
        "--password",
        metavar="PASS",
        help="primary Matrix password for --auto --server",
    )
    parser.add_argument(
        "--room-id",
        metavar="ROOM_ID",
        help="target encrypted Matrix room ID for --auto --server (auto-discovered/created if omitted)",
    )
    parser.add_argument(
        "--peer-username",
        metavar="USER2",
        help="optional peer Matrix username for remote-share phases under --auto --server",
    )
    parser.add_argument(
        "--peer-password",
        metavar="PASS2",
        help="optional peer Matrix password for remote-share phases under --auto --server",
    )
    parser.add_argument(
        "--phase-timeout",
        type=_positive_float,
        default=DEFAULT_PHASE_TIMEOUT_SECONDS,
        help=f"per-phase state transition timeout in seconds for --auto mode (default: {DEFAULT_PHASE_TIMEOUT_SECONDS})",
    )
    parser.add_argument(
        "--manual",
        action="store_true",
        help="force legacy Enter-prompt workflow instead of RATRIX_PERF_STATE_FILE auto-detection",
    )
    parser.add_argument(
        "--state-file",
        metavar="PATH",
        help="override RATRIX_PERF_STATE_FILE path (enables auto-detection with --attach)",
    )
    parser.add_argument(
        "--local-stack",
        action="store_true",
        help="start local Matrix + LiveKit stack via local_test_stack.py and launch an on-demand peer client for Phase 7",
    )
    parser.add_argument(
        "--peer-binary",
        metavar="PATH",
        help="binary for Phase 7 peer Ratrix instance (default: --launch binary; required with --attach --local-stack unless Phase 7 is skipped)",
    )
    parser.add_argument(
        "--keep-store",
        action="store_true",
        help="keep auto-created temporary XDG/store directories after exit",
    )
    parser.add_argument(
        "--keep-stack",
        action="store_true",
        help="leave local stack containers running after exit (note: in-process JWT focus server stops when this script exits)",
    )
    parser.add_argument("--version", help="version label (default: git describe --tags --always --dirty)")
    parser.add_argument("--output-dir", default=DEFAULT_OUTPUT_DIR, help=f"baseline directory (default: {DEFAULT_OUTPUT_DIR})")
    parser.add_argument("--history-out", help="override HISTORY.md output path for --update-history")
    parser.add_argument(
        "--sample-seconds",
        type=_positive_float,
        default=DEFAULT_SAMPLE_SECONDS,
        help=f"sampling duration per phase in seconds (default: {DEFAULT_SAMPLE_SECONDS})",
    )
    parser.add_argument(
        "--sample-interval",
        type=_positive_float,
        default=DEFAULT_SAMPLE_INTERVAL,
        help=f"sampling interval in seconds (default: {DEFAULT_SAMPLE_INTERVAL})",
    )
    parser.add_argument(
        "--settle-seconds",
        type=_nonneg_float,
        default=DEFAULT_SETTLE_SECONDS,
        help=f"settle countdown for recovery phases in seconds (default: {DEFAULT_SETTLE_SECONDS})",
    )
    parser.add_argument("--skip-phases", help="comma-separated phase names to skip")
    parser.add_argument("--compare", metavar="BASELINE_JSON", help="inline comparison baseline during capture")
    parser.add_argument(
        "--fail-on-regression",
        action="store_true",
        help="exit with status 2 if any metric classifies as REGRESSION",
    )
    parser.add_argument(
        "--update-history",
        action="store_true",
        help="scan <output-dir>/*.json and regenerate HISTORY.md",
    )
    parser.add_argument(
        "extra_args",
        nargs=argparse.REMAINDER,
        help="extra arguments forwarded to --launch binary after '--'",
    )
    args = parser.parse_args(argv)
    if args.extra_args and args.extra_args[0] == "--":
        args.extra_args = args.extra_args[1:]
    if not (args.self_test or args.diff or args.attach is not None or args.launch or args.update_history):
        parser.error("choose --launch, --attach, --diff, --update-history, or --self-test")
    if args.auto:
        if args.manual:
            parser.error("--auto cannot be combined with --manual")
        if not args.launch:
            parser.error("--auto requires --launch")
        if args.server:
            if args.local_stack:
                parser.error("--server cannot be combined with --local-stack")
            if not args.username or not args.password:
                parser.error("--server requires --username and --password")
            if bool(args.peer_username) != bool(args.peer_password):
                parser.error("--peer-username and --peer-password must be provided together")
        else:
            if any((args.username, args.password, args.room_id, args.peer_username, args.peer_password)):
                parser.error("--username/--password/--room-id/--peer-* require --server")
            args.local_stack = True
    else:
        if any((args.server, args.username, args.password, args.room_id, args.peer_username, args.peer_password)):
            parser.error("--server/--username/--password/--room-id/--peer-* require --auto")
    if args.extra_args and not args.launch:
        parser.error("extra arguments after '--' are only valid with --launch")
    if args.store_dir and not args.launch:
        parser.error("--store-dir is only valid with --launch")
    if args.state_file and not (args.launch or args.attach is not None):
        parser.error("--state-file is only valid with --launch or --attach")
    if args.local_stack and not (args.launch or args.attach is not None):
        parser.error("--local-stack requires --launch or --attach")
    if args.peer_binary and not (args.local_stack or args.auto):
        parser.error("--peer-binary requires --local-stack or --auto")
    if args.keep_stack and not args.local_stack:
        parser.error("--keep-stack requires --local-stack")
    if args.keep_store and not (args.local_stack or args.launch):
        parser.error("--keep-store requires --local-stack or --launch")
    return args


def _encrypted_room_display_name() -> str:
    return str(local_test_stack.build_encrypted_test_room_payload([]).get("name", "Ratrix Local Encrypted"))


def create_isolated_xdg_dir(prefix: str) -> Tuple[Path, Dict[str, str]]:
    """Create a disposable XDG root and return (root_path, isolated_env) via local_test_stack."""
    root = Path(tempfile.mkdtemp(prefix=prefix)).resolve()
    env = local_test_stack.build_isolated_xdg_env(root)
    for var in (
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_CACHE_HOME",
        "XDG_STATE_HOME",
        "RATRIX_STORE_DIR",
        "RATRIX_CACHE_DIR",
    ):
        Path(env[var]).mkdir(parents=True, exist_ok=True)
    return root, env


def build_local_test_stack() -> Any:
    """Construct a LocalTestStack configured without Element Web (auto-detects kiri/docker/podman)."""
    stack_args = local_test_stack.parse_args(["--mode", "auto", "--no-element-web"])
    return local_test_stack.LocalTestStack(stack_args)


def format_local_stack_banner(stack: Any, primary_store_dir: Optional[str] = None) -> str:
    alice = stack.accounts["alice"]
    bob = stack.accounts["bob"]
    rooms = stack.rooms
    room_name = _encrypted_room_display_name()
    room_id = rooms["encrypted_room_id"]
    room_alias = rooms.get("encrypted_room_alias") or "(none — join via room name or ID)"
    width = 76

    def row(text: str = "") -> str:
        return f"| {text:<{width}} |"

    sep = "+" + "=" * (width + 2) + "+"
    mid = "+" + "-" * (width + 2) + "+"
    lines = [
        sep,
        row("RATRIX LOCAL MATRIX + LIVEKIT STACK READY (PERFORMANCE BASELINE)"),
        sep,
        row(f"Homeserver URL : {stack.homeserver_url}"),
        row(f"LiveKit SFU    : {stack.livekit_url} (JWT: {stack.jwt_service_url})"),
        row(f"Runtime        : {getattr(stack, 'runtime', 'unknown')}"),
        mid,
        row("Account 1 (Primary Profiled Client — sign in at Phase 2)"),
        row(f"  Username     : {alice['username']}"),
        row(f"  Password     : {alice['password']}"),
        row(f"  MXID         : {alice['user_id']}"),
        row(f"  Store Dir    : {primary_store_dir or '(existing process)'}"),
        mid,
        row("Account 2 (Peer Screenshare Client — launched on demand in Phase 7)"),
        row(f"  Username     : {bob['username']}"),
        row(f"  Password     : {bob['password']}"),
        row(f"  MXID         : {bob['user_id']}"),
        mid,
        row("Pre-created E2EE Room (both accounts joined & ready)"),
        row(f"  Room Name    : {room_name}"),
        row(f"  Room ID      : {room_id}"),
        row(f"  Room Alias   : {room_alias}"),
        sep,
    ]
    return "\n".join(lines)


def format_peer_launch_banner(stack: Any, peer_pid: int, peer_store_dir: str) -> str:
    bob = stack.accounts["bob"]
    room_name = _encrypted_room_display_name()
    room_id = stack.rooms["encrypted_room_id"]
    lines = [
        "\n  --- Phase 7 On-Demand Peer Client Launched ---",
        f"  Peer PID       : {peer_pid}",
        f"  Peer Store Dir : {peer_store_dir}",
        f"  Homeserver URL : {stack.homeserver_url}",
        f"  Account 2 User : {bob['username']} ({bob['user_id']})",
        f"  Account 2 Pass : {bob['password']}",
        f"  E2EE Room      : {room_name} ({room_id})",
        "  Steps: sign in as Account 2 on the peer, join the E2EE call,",
        "         start a default 1080p60 screenshare, watch it on the primary",
        "         client. Peer stays running for Phase 8 (Stop Watching) and",
        "         closes automatically before Phase 9 (post_remote_share).",
        "  ----------------------------------------------",
    ]
    return "\n".join(lines)


def stop_process_gracefully(proc: Any, label: str = "process", timeout_s: float = 5.0) -> Tuple[bool, Optional[int]]:
    """Terminate and reap a Popen-like process, escalating to SIGKILL after timeout_s."""
    code = proc.poll()
    if code is not None:
        return False, code
    forced = False
    try:
        proc.terminate()
    except OSError:
        return False, proc.poll()
    try:
        code = proc.wait(timeout=timeout_s)
    except subprocess.TimeoutExpired:
        forced = True
        try:
            proc.kill()
        except OSError:
            pass
        try:
            code = proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            code = proc.poll()
    except OSError:
        code = proc.poll()
    if forced:
        print(f"  [{label}] did not exit within {timeout_s:.1f}s; sent SIGKILL (exit_code={code})")
    return forced, code


def _launch_binary(
    binary: str,
    store_dir: Optional[str],
    extra_args: Sequence[str],
    *,
    env_override: Optional[Dict[str, str]] = None,
) -> Tuple[subprocess.Popen[bytes], Path]:
    resolved = shutil.which(binary)
    bin_path = Path(resolved).resolve() if resolved else Path(binary).resolve()
    if not bin_path.is_file():
        raise BaselineError(f"binary not found: {binary}")
    env = dict(env_override) if env_override is not None else dict(os.environ)
    if store_dir:
        Path(store_dir).mkdir(parents=True, exist_ok=True)
        env["RATRIX_STORE_DIR"] = str(Path(store_dir).resolve())
    proc = subprocess.Popen(
        [str(bin_path), *extra_args],
        env=env,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    # Brief pause to surface immediate startup errors.
    time.sleep(0.25)
    code = proc.poll()
    if code is not None:
        raise BaselineError(f"launched binary exited immediately with code {code}: {bin_path}")
    return proc, bin_path


def run_capture(
    args: argparse.Namespace,
    *,
    _stack_factory: Optional[Callable[[], Any]] = None,
    _launch_fn: Optional[Callable[..., Tuple[Any, Path]]] = None,
    _xdg_factory: Optional[Callable[[str], Tuple[Path, Dict[str, str]]]] = None,
    _sample_phase_fn: Optional[Callable[..., Dict[str, Any]]] = None,
    _shutdown_phase_fn: Optional[Callable[..., Dict[str, Any]]] = None,
    _provenance_fn: Optional[Callable[..., Dict[str, Any]]] = None,
    _clock_fn: Callable[[], float] = time.monotonic,
    _sleep_fn: Callable[[float], None] = time.sleep,
    _is_alive_fn: Callable[[int, Optional[Any]], Tuple[bool, Optional[int]]] = _pid_is_alive,
    _room_resolver_fn: Optional[Callable[..., str]] = None,
) -> int:
    skipped = set(parse_skip_phases(args.skip_phases))
    auto_control_mode = bool(getattr(args, "auto", False))
    attach_mode = args.attach is not None
    external_no_peer = bool(
        auto_control_mode
        and getattr(args, "server", None)
        and not (getattr(args, "peer_username", None) and getattr(args, "peer_password", None))
    )
    auto_skipped_no_peer: set[str] = set()
    if external_no_peer:
        for p_name in ("remote_share_1080p60", "remote_share_stopped_watching", "post_remote_share"):
            if p_name not in skipped:
                auto_skipped_no_peer.add(p_name)
                skipped.add(p_name)

    has_peer_config = bool(
        args.local_stack
        or (auto_control_mode and getattr(args, "peer_username", None) and getattr(args, "peer_password", None))
    )
    needs_peer = bool(has_peer_config and "remote_share_1080p60" not in skipped)
    peer_binary_arg: Optional[str] = args.peer_binary or (args.launch if not attach_mode else None)
    if needs_peer and not peer_binary_arg:
        raise BaselineError(
            "--peer-binary is required when combining --attach with --local-stack "
            "unless remote_share_1080p60 is skipped"
        )

    base_report = load_report(Path(args.compare)) if args.compare else None
    version = args.version or resolve_default_version()
    out_dir = Path(args.output_dir)
    out_dir.mkdir(parents=True, exist_ok=True)

    stack_factory = _stack_factory or build_local_test_stack
    launch_fn = _launch_fn or _launch_binary
    xdg_factory = _xdg_factory or create_isolated_xdg_dir
    sample_phase_fn = _sample_phase_fn or capture_sampling_phase
    shutdown_phase_fn = _shutdown_phase_fn or capture_shutdown_phase
    provenance_fn = _provenance_fn or collect_provenance
    room_resolver_fn = _room_resolver_fn or resolve_or_create_external_encrypted_room

    stack: Optional[Any] = None
    primary_proc: Optional[Any] = None
    peer_proc: Optional[Any] = None
    auto_controller: Optional[AutoPerfController] = None
    auto_temp_dirs: List[Path] = []
    primary_store_dir: Optional[str] = (
        str(Path(args.store_dir).resolve()) if args.store_dir else None
    )
    binary_path: Optional[Path] = None
    phases_out: Dict[str, Any] = {}
    aborted = False
    abort_exit_code = 130
    sigterm_triggered = False
    prev_sigterm = None

    def _on_sigterm(_signum: int, _frame: Any) -> None:
        nonlocal sigterm_triggered
        sigterm_triggered = True
        raise KeyboardInterrupt

    if hasattr(signal, "SIGTERM"):
        try:
            prev_sigterm = signal.signal(signal.SIGTERM, _on_sigterm)
        except ValueError:
            prev_sigterm = None

    try:
        if args.local_stack:
            stack = stack_factory()
            stack.start()

        auto_target: Optional[AutoTargetConfig] = None
        if auto_control_mode:
            if stack is not None:
                alice = stack.accounts["alice"]
                bob = stack.accounts["bob"]
                auto_target = AutoTargetConfig(
                    homeserver_url=stack.homeserver_url,
                    username=alice["username"],
                    password=alice["password"],
                    room_id=stack.rooms["encrypted_room_id"],
                    peer_username=bob["username"],
                    peer_password=bob["password"],
                )
            else:
                server_url = str(args.server)
                room_id = args.room_id or room_resolver_fn(
                    server_url,
                    args.username,
                    args.password,
                    args.peer_username,
                    args.peer_password,
                )
                auto_target = AutoTargetConfig(
                    homeserver_url=server_url,
                    username=str(args.username),
                    password=str(args.password),
                    room_id=str(room_id),
                    peer_username=args.peer_username,
                    peer_password=args.peer_password,
                )

        state_file_path: Optional[Path] = None
        control_file_path: Optional[Path] = None
        use_auto = auto_control_mode or (not bool(getattr(args, "manual", False)))
        if use_auto:
            if getattr(args, "state_file", None):
                state_file_path = Path(args.state_file).resolve()
                state_file_path.parent.mkdir(parents=True, exist_ok=True)
            elif not attach_mode:
                state_tmp_dir = Path(tempfile.mkdtemp(prefix="ratrix-perf-state-")).resolve()
                auto_temp_dirs.append(state_tmp_dir)
                state_file_path = state_tmp_dir / "state.jsonl"
            else:
                print("[auto] --attach used without --state-file; falling back to --manual.")
                use_auto = False

        if auto_control_mode:
            ctrl_tmp_dir = Path(tempfile.mkdtemp(prefix="ratrix-perf-control-")).resolve()
            auto_temp_dirs.append(ctrl_tmp_dir)
            control_file_path = ctrl_tmp_dir / "control.jsonl"

        if attach_mode:
            pid = int(args.attach)
            alive, _ = _is_alive_fn(pid, None)
            if not alive:
                raise BaselineError(f"pid {pid} is not running")
            binary_path = _resolve_pid_binary(pid)
        else:
            primary_env: Optional[Dict[str, str]] = None
            if (args.local_stack or auto_control_mode) and not args.store_dir:
                primary_xdg_root, primary_env = xdg_factory("ratrix-perf-primary-xdg-")
                auto_temp_dirs.append(primary_xdg_root)
                primary_store_dir = primary_env["RATRIX_STORE_DIR"]
            if state_file_path is not None:
                if primary_env is None:
                    primary_env = dict(os.environ)
                primary_env[PERF_STATE_FILE_ENV] = str(state_file_path)
            if control_file_path is not None:
                if primary_env is None:
                    primary_env = dict(os.environ)
                primary_env[PERF_CONTROL_FILE_ENV] = str(control_file_path)
            primary_proc, binary_path = launch_fn(
                args.launch,
                args.store_dir,
                args.extra_args,
                env_override=primary_env,
            )
            pid = primary_proc.pid
            print(f"Launched {binary_path} (pid={pid})")

        tailer: Optional[PerfStateTailer] = (
            PerfStateTailer(state_file_path, pid) if (use_auto and state_file_path is not None) else None
        )
        if auto_control_mode:
            assert tailer is not None and control_file_path is not None and auto_target is not None
            auto_controller = AutoPerfController(
                primary_pid=pid,
                primary_proc=primary_proc,
                primary_tailer=tailer,
                primary_control=PerfControlWriter(control_file_path),
                target=auto_target,
                peer_binary=peer_binary_arg,
                phase_timeout_s=float(getattr(args, "phase_timeout", DEFAULT_PHASE_TIMEOUT_SECONDS)),
                launch_fn=launch_fn,
                xdg_factory=xdg_factory,
                auto_temp_dirs=auto_temp_dirs,
                primary_store_dir=primary_store_dir,
                _clock_fn=_clock_fn,
                _sleep_fn=_sleep_fn,
                _is_alive_fn=_is_alive_fn,
            )
        auto_active = tailer is not None and not auto_control_mode
        auto_first_wait = True

        if stack is not None:
            print("\n" + format_local_stack_banner(stack, primary_store_dir=primary_store_dir))

        has_nvidia_smi = shutil.which("nvidia-smi") is not None
        provenance = provenance_fn(
            version=version,
            binary_path=binary_path,
            attach_mode=attach_mode,
            extra_args=args.extra_args,
            local_stack=bool(args.local_stack),
            peer_on_same_host=needs_peer,
        )

        mode_label = "auto-control" if auto_control_mode else ("auto" if auto_active else "manual")
        print(
            f"\nRatrix {len(PHASES)}-phase baseline capture — version={version}, pid={pid}, "
            f"mode={mode_label}, "
            f"sample={args.sample_seconds}s @ {args.sample_interval}s, settle={args.settle_seconds}s"
        )
        if auto_skipped_no_peer:
            print(
                "[auto] --server provided without --peer-username/--peer-password; "
                "skipping remote-peer phases (remote_share_1080p60, remote_share_stopped_watching, post_remote_share)."
            )
        if skipped:
            print(f"Skipping phases: {', '.join(p for p in PHASE_NAMES if p in skipped)}")

        def _close_peer_before_post_remote(reason: str) -> None:
            nonlocal peer_proc, peer_closed_before_post_remote
            if peer_proc is not None:
                p_pid = peer_proc.pid
                forced, p_code = stop_process_gracefully(
                    peer_proc, label="peer Ratrix", timeout_s=5.0
                )
                peer_proc = None
                peer_closed_before_post_remote = True
                print(
                    f"  [peer] Closed peer Ratrix (pid={p_pid}, exit_code={p_code}, "
                    f"forced={forced}) {reason}."
                )

        peer_closed_before_post_remote = False
        completed_phases: set[str] = set()
        vram_telemetry_seen = False
        for spec in PHASES:
            if spec.name in skipped:
                if not auto_control_mode and spec.name == "remote_share_stopped_watching":
                    _close_peer_before_post_remote("before post_remote_share settle")
                if spec.name in auto_skipped_no_peer:
                    phases_out[spec.name] = {"status": "skipped", "skip_reason": "no_peer_credentials"}
                else:
                    phases_out[spec.name] = {"status": "skipped"}
                continue
            if spec.is_shutdown:
                if auto_controller is not None:
                    if shutdown_phase_fn is capture_shutdown_phase:
                        phases_out[spec.name] = auto_controller.capture_shutdown(spec)
                    else:
                        auto_controller.teardown_peer()
                        auto_controller.primary_control.send("quit")
                        phases_out[spec.name] = shutdown_phase_fn(spec, pid, primary_proc)
                    continue
                _close_peer_before_post_remote("before app_shutdown")
                if auto_active and tailer is not None and shutdown_phase_fn is capture_shutdown_phase:
                    phases_out[spec.name] = capture_shutdown_phase_auto(spec, tailer, pid, primary_proc)
                else:
                    phases_out[spec.name] = shutdown_phase_fn(spec, pid, primary_proc)
                continue

            if auto_controller is not None:
                auto_controller.prepare_phase(spec, completed_phases, skipped)
                wait_for_ready = False
            else:
                if spec.name == "logged_in_idle" and stack is not None:
                    alice = stack.accounts["alice"]
                    print(
                        f"  [creds] @alice: {alice['user_id']} | pw={alice['password']} | hs={stack.homeserver_url}"
                    )

                if spec.name == "remote_share_1080p60" and needs_peer and peer_proc is None:
                    peer_xdg_root, peer_env = xdg_factory("ratrix-perf-peer-xdg-")
                    auto_temp_dirs.append(peer_xdg_root)
                    peer_env.pop(PERF_STATE_FILE_ENV, None)
                    peer_env.pop(PERF_CONTROL_FILE_ENV, None)
                    peer_store_dir = peer_env["RATRIX_STORE_DIR"]
                    if primary_store_dir and Path(peer_store_dir).resolve() == Path(primary_store_dir).resolve():
                        raise BaselineError("peer store dir collided with primary store dir")
                    assert peer_binary_arg is not None
                    peer_proc, _peer_bin_path = launch_fn(
                        peer_binary_arg,
                        None,
                        (),
                        env_override=peer_env,
                    )
                    if stack is not None:
                        print(format_peer_launch_banner(stack, peer_proc.pid, peer_store_dir))
                        bob = stack.accounts["bob"]
                        print(
                            f"  [creds] @bob: {bob['user_id']} | pw={bob['password']} "
                            f"| room={stack.rooms['encrypted_room_id']}"
                        )

                if spec.name == "post_remote_share":
                    _close_peer_before_post_remote("before post_remote_share settle")
                    if peer_closed_before_post_remote:
                        print("\n  [peer] Peer client is already stopped; post_remote_share measures primary recovery only.")

                wait_for_ready = True
                if auto_active and tailer is not None:
                    outcome, exit_code = wait_for_phase_auto(
                        spec,
                        tailer,
                        pid,
                        primary_proc,
                        completed_phases,
                        skipped,
                        allow_startup_fallback=auto_first_wait,
                    )
                    auto_first_wait = False
                    if outcome == "exited":
                        phases_out[spec.name] = {
                            "status": "failed",
                            "reason": "process_exited",
                            "exit_code": exit_code,
                            "last_perf_state": tailer.latest_state,
                        }
                        raise BaselineError(
                            f"pid {pid} exited before phase '{spec.name}' "
                            f"(exit_code={exit_code}, last_state={_format_perf_state_brief(tailer.latest_state)})"
                        )
                    if outcome in ("skip", "jumped"):
                        phases_out[spec.name] = {
                            "status": "skipped",
                            "skip_reason": "auto_jumped" if outcome == "jumped" else "user_skip",
                        }
                        if spec.name == "remote_share_stopped_watching":
                            _close_peer_before_post_remote("before post_remote_share settle")
                        continue
                    if outcome in ("manual", "fallback_manual"):
                        auto_active = False
                        wait_for_ready = True
                    else:
                        wait_for_ready = False

            sample_kwargs: Dict[str, Any] = {
                "spec": spec,
                "pid": pid,
                "proc": primary_proc,
                "sample_seconds": args.sample_seconds,
                "sample_interval": args.sample_interval,
                "settle_seconds": args.settle_seconds,
                "has_nvidia_smi": has_nvidia_smi,
            }
            if sample_phase_fn is capture_sampling_phase:
                sample_kwargs["wait_for_ready"] = wait_for_ready
                sample_kwargs["missing_vram_is_zero"] = bool(
                    vram_telemetry_seen and spec.name == "closed_to_tray"
                )
            phase_res = sample_phase_fn(**sample_kwargs)
            phases_out[spec.name] = phase_res
            completed_phases.add(spec.name)
            if _phase_has_vram_telemetry(phase_res):
                vram_telemetry_seen = True
            if not auto_control_mode and spec.name == "remote_share_stopped_watching":
                _close_peer_before_post_remote("after remote_share_stopped_watching")
    except KeyboardInterrupt:
        aborted = True
        abort_exit_code = 143 if sigterm_triggered else 130
        reason = "SIGTERM" if sigterm_triggered else "user interrupt"
        print(f"\nAborted by {reason}; running cleanup.", file=sys.stderr)
    except Exception:
        aborted = True
        raise
    finally:
        prev_sigint = None
        try:
            prev_sigint = signal.signal(signal.SIGINT, signal.SIG_IGN)
            if hasattr(signal, "SIGTERM"):
                signal.signal(signal.SIGTERM, signal.SIG_IGN)
        except ValueError:
            prev_sigint = None
        try:
            if auto_controller is not None:
                auto_controller.teardown_peer()
            if peer_proc is not None:
                stop_process_gracefully(peer_proc, label="peer Ratrix", timeout_s=5.0)
                peer_proc = None
            if primary_proc is not None and aborted:
                alive, _ = _is_alive_fn(primary_proc.pid, primary_proc)
                if alive:
                    stop_process_gracefully(primary_proc, label="primary Ratrix", timeout_s=5.0)
            if stack is not None:
                if args.keep_stack:
                    runtime = getattr(stack, "runtime", "docker")
                    containers = list(getattr(stack, "started_containers", []) or [])
                    manifest = (getattr(stack, "layout", {}) or {}).get("manifest_path")
                    print(
                        f"[local-stack] Keeping containers running (--keep-stack): {', '.join(containers) or 'none'}"
                    )
                    if manifest:
                        print(f"[local-stack] Manifest: {manifest}")
                    if containers:
                        print(f"[local-stack] Manual cleanup: {runtime} rm -f {' '.join(containers)}")
                    print(
                        "[local-stack] Note: the in-process MatrixRTC JWT focus HTTP server stops when this script exits."
                    )
                else:
                    stack.teardown()
            if auto_temp_dirs:
                if args.keep_store:
                    for tmp_dir in auto_temp_dirs:
                        print(f"[store] Keeping temp directory (--keep-store): {tmp_dir}")
                else:
                    for tmp_dir in auto_temp_dirs:
                        shutil.rmtree(tmp_dir, ignore_errors=True)
        finally:
            try:
                if prev_sigint is not None:
                    signal.signal(signal.SIGINT, prev_sigint)
                if prev_sigterm is not None and hasattr(signal, "SIGTERM"):
                    signal.signal(signal.SIGTERM, prev_sigterm)
            except ValueError:
                pass

    if aborted:
        return abort_exit_code

    apply_tray_vram_teardown(phases_out)
    report: Dict[str, Any] = {
        "schema_version": SCHEMA_VERSION,
        "provenance": provenance,
        "config": {
            "sample_seconds": args.sample_seconds,
            "sample_interval": args.sample_interval,
            "settle_seconds": args.settle_seconds,
            "skipped_phases": [p for p in PHASE_NAMES if p in skipped],
        },
        "phases": phases_out,
        "recovery_deltas": compute_recovery_deltas(phases_out),
        "shutdown_check": compute_shutdown_check(phases_out.get("app_shutdown")),
    }

    comparison: Optional[Dict[str, Any]] = None
    if base_report is not None:
        comparison = compare_reports(base_report, report)

    stem = sanitize_filename_label(version)
    json_path = out_dir / f"{stem}.json"
    md_path = out_dir / f"{stem}.md"
    json_path.write_text(serialize_report(report), encoding="utf-8")
    md_path.write_text(format_report_markdown(report, comparison), encoding="utf-8")
    print(f"\nWrote baseline JSON: {json_path}")
    print(f"Wrote baseline report: {md_path}")

    if comparison is not None:
        print("\n" + format_comparison_markdown(comparison))

    if args.update_history:
        history_path = update_history(out_dir, Path(args.history_out) if args.history_out else None)
        print(f"Updated history: {history_path}")

    if comparison is not None and args.fail_on_regression and comparison["overall"] == "REGRESSION":
        return 2
    return 0


def run_diff(base_path: str, target_path: str, fail_on_regression: bool) -> int:
    base = load_report(Path(base_path))
    target = load_report(Path(target_path))
    diff = compare_reports(base, target)
    print(format_comparison_markdown(diff), end="")
    if fail_on_regression and diff["overall"] == "REGRESSION":
        return 2
    return 0


# --- self-test ------------------------------------------------------------


def _make_synthetic_phase(
    *,
    rss_avg: float = 200.0,
    rss_max: Optional[float] = None,
    rss_end: Optional[float] = None,
    pd_end: float = 65.0,
    heap_end: float = 20.0,
    anon_end: float = 45.0,
    vram_avg: Optional[float] = 50.0,
    vram_max: Optional[float] = None,
    vram_end: Optional[float] = None,
    threads: int = 24,
    fds: int = 80,
    pw_memfd_count: int = 0,
    pw_memfd_mb: float = 0.0,
    nv_fds: int = 4,
    cpu_avg: float = 0.8,
) -> Dict[str, Any]:
    r_max = rss_avg + 5.0 if rss_max is None else rss_max
    r_end = rss_avg if rss_end is None else rss_end
    if vram_avg is None:
        vram_dict: Dict[str, Optional[float]] = {"avg": None, "max": None, "end": None}
    else:
        vram_dict = {
            "avg": vram_avg,
            "max": vram_avg if vram_max is None else vram_max,
            "end": vram_avg if vram_end is None else vram_end,
        }
    return {
        "status": "completed",
        "sample_count": 30,
        "duration_s": 15.0,
        "settle_s": 0.0,
        "rss_mb": {"avg": rss_avg, "p95": r_max, "max": r_max, "end": r_end},
        "private_dirty_mb": {"avg": pd_end, "max": pd_end + 1.0, "end": pd_end},
        "private_clean_mb": {"end": 12.0},
        "shared_clean_mb": {"end": 48.0},
        "pss_mb": {"avg": rss_avg * 0.65, "max": rss_avg * 0.65 + 2.0, "end": rss_avg * 0.65},
        "pss_file_mb": {"end": 30.0},
        "file_pmd_mapped_mb": {"end": 8.0},
        "anon_huge_pages_mb": {"end": 2.0},
        "heap_mb": {"end": heap_end},
        "anon_mb": {"end": anon_end},
        "vram_mb": vram_dict,
        "vram_source": "compute-apps" if vram_avg is not None else None,
        "threads": {"avg": float(threads), "max": threads + 1, "end": threads},
        "fds_total": {"max": fds + 2, "end": fds},
        "pipewire_memfd_count": {"end": pw_memfd_count},
        "pipewire_memfd_mb": {"end": pw_memfd_mb},
        "nvidia_dev_fds": {"end": nv_fds},
        "cpu_pct": {"avg": cpu_avg, "max": cpu_avg + 0.5},
    }


def _make_synthetic_report(
    version: str,
    *,
    timestamp_utc: str = "2026-12-19T12:00:00+00:00",
    idle_rss: float = 190.0,
    idle_pd: float = 60.0,
    idle_cpu: float = 0.7,
    idle_vram: Optional[float] = 48.0,
    idle_threads: int = 22,
    voice_rss: float = 280.0,
    post_voice_rss: float = 192.0,
    local_rss_max: float = 520.0,
    post_local_rss: float = 282.0,
    remote_rss_max: float = 490.0,
    post_remote_rss: float = 281.0,
    post_disc_rss: float = 193.0,
    shutdown_ms: float = 420.0,
    skip: Sequence[str] = (),
) -> Dict[str, Any]:
    skip_set = set(skip)
    phases: Dict[str, Any] = {
        "logged_out_idle": _make_synthetic_phase(rss_avg=140.0, pd_end=40.0, vram_avg=idle_vram, threads=16, cpu_avg=0.3),
        "logged_in_idle": _make_synthetic_phase(
            rss_avg=idle_rss, pd_end=idle_pd, vram_avg=idle_vram, threads=idle_threads, cpu_avg=idle_cpu
        ),
        "voice_call_encrypted": _make_synthetic_phase(
            rss_avg=voice_rss, pd_end=95.0, vram_avg=idle_vram, threads=36, fds=110, cpu_avg=4.5
        ),
        "post_voice_call": _make_synthetic_phase(
            rss_avg=post_voice_rss, pd_end=idle_pd + 1.0, vram_avg=idle_vram, threads=idle_threads, cpu_avg=idle_cpu
        ),
        "local_share_1080p60": _make_synthetic_phase(
            rss_avg=local_rss_max - 20.0, rss_max=local_rss_max, pd_end=180.0,
            vram_avg=140.0 if idle_vram is not None else None, threads=46, fds=140,
            pw_memfd_count=4, pw_memfd_mb=32.0, cpu_avg=9.0,
        ),
        "post_local_share": _make_synthetic_phase(
            rss_avg=post_local_rss, pd_end=96.0, vram_avg=idle_vram, threads=36, fds=111, cpu_avg=4.6
        ),
        "remote_share_1080p60": _make_synthetic_phase(
            rss_avg=remote_rss_max - 15.0, rss_max=remote_rss_max, pd_end=165.0,
            vram_avg=120.0 if idle_vram is not None else None, threads=44, fds=125, cpu_avg=8.0,
        ),
        "post_remote_share": _make_synthetic_phase(
            rss_avg=post_remote_rss, pd_end=95.5, vram_avg=idle_vram, threads=36, fds=110, cpu_avg=4.5
        ),
        "post_full_disconnect": _make_synthetic_phase(
            rss_avg=post_disc_rss, pd_end=idle_pd + 2.0, vram_avg=idle_vram, threads=idle_threads, cpu_avg=idle_cpu
        ),
        "app_shutdown": {
            "status": "completed",
            "trigger": "sigterm",
            "already_exited": False,
            "shutdown_ms": shutdown_ms,
            "exit_code": 0,
            "budget_ms": DEFAULT_SHUTDOWN_BUDGET_MS,
            "hung": shutdown_ms > DEFAULT_SHUTDOWN_BUDGET_MS,
            "timed_out": False,
            "forced_kill": False,
            "budget_pass": shutdown_ms <= DEFAULT_SHUTDOWN_BUDGET_MS,
            "sample_count": 0,
            "duration_s": round(shutdown_ms / 1000.0, 3),
        },
    }
    for name in skip_set:
        phases[name] = {"status": "skipped"}
    return {
        "schema_version": SCHEMA_VERSION,
        "provenance": {
            "version": version,
            "git_commit": "abcdef123456",
            "git_dirty": False,
            "timestamp_utc": timestamp_utc,
            "mode": "launch",
            "binary_path": "/tmp/ratrix",
            "binary_sha256": "0" * 64,
            "binary_size_mb": 42.5,
            "nvenc_compiled": True,
            "vaapi_compiled": True,
            "os": "Test Linux",
            "kernel": "6.12.0",
            "cpu": "Test CPU",
            "gpu": "Test GPU" if idle_vram is not None else None,
            "driver_version": "570.00" if idle_vram is not None else None,
            "session_type": "wayland (KDE)",
            "extra_args": [],
        },
        "config": {
            "sample_seconds": 15.0,
            "sample_interval": 0.5,
            "settle_seconds": 10.0,
            "skipped_phases": list(skip_set),
        },
        "phases": phases,
        "recovery_deltas": compute_recovery_deltas(phases),
        "shutdown_check": compute_shutdown_check(phases.get("app_shutdown")),
    }


def run_self_test() -> int:
    results: List[Tuple[str, bool, str]] = []

    def check(name: str, fn: Callable[[], Any], expected: Any) -> None:
        try:
            got = fn()
        except Exception as exc:  # pragma: no cover - test harness capture
            results.append((name, False, f"{type(exc).__name__}: {exc}"))
            return
        results.append((name, got == expected, f"expected {expected!r}, got {got!r}"))

    # 1. Reused parsing helpers (mem_probe + live_audit integration).
    fd_fixture = {
        "total": 9,
        "by_category": {
            "socket": 2,
            "/memfd:pipewire-memfd (deleted)": 3,
            "/memfd:wayland-shm (deleted)": 1,
            "/dev/nvidia0": 2,
            "/dev/nvidiactl": 1,
        },
    }
    check(
        "fd metrics: pipewire memfd excludes wayland shm and counts nvidia devs",
        lambda: extract_fd_metrics(fd_fixture),
        {"fds_total": 9, "pipewire_memfd_count": 3, "nvidia_dev_fds": 3},
    )

    smaps_fixture = (
        "01000000-02000000 rw-p 00000000 00:00 0 [heap]\nRss: 20480 kB\nPss: 20480 kB\nPrivate_Dirty: 18000 kB\n"
        "7f0000000000-7f0004000000 rw-p 00000000 00:00 0 \nRss: 10240 kB\nPss: 10240 kB\nPrivate_Dirty: 10240 kB\n"
        "7f0030000000-7f0031000000 rw-s 00000000 00:01 4 /memfd:pipewire-memfd (deleted)\nRss: 8192 kB\nPss: 8192 kB\nPrivate_Dirty: 0 kB\n"
        "7f0031000000-7f0032000000 rw-s 00000000 00:01 5 /memfd:wayland-shm (deleted)\nRss: 4096 kB\nPss: 4096 kB\nPrivate_Dirty: 0 kB\n"
    )
    check(
        "smaps phase metrics via mem_probe.parse_smaps",
        lambda: compute_smaps_phase_metrics(mem_probe.parse_smaps(smaps_fixture)),
        {
            "heap_mb": 20.0,
            "anon_mb": 10.0,
            "pipewire_memfd_mb": 8.0,
            "gpu_drm_dirty_mb": 0.0,
            "memfd_shm_dirty_mb": 0.0,
            "shared_lib_dirty_mb": 0.0,
            "stack_dirty_mb": 0.0,
            "binary_other_dirty_mb": 0.0,
        },
    )

    rollup_full_fixture = (
        "55be71156000-7ffed66c6000 ---p 00000000 00:00 0 [rollup]\n"
        "Rss:              102400 kB\n"
        "Pss:               61440 kB\n"
        "Pss_File:          20480 kB\n"
        "Shared_Clean:      32768 kB\n"
        "Private_Clean:      8192 kB\n"
        "Private_Dirty:     40960 kB\n"
        "AnonHugePages:      2048 kB\n"
        "FilePmdMapped:      6144 kB\n"
    )
    check(
        "smaps_rollup: parses all 7 fields into MiB",
        lambda: parse_smaps_rollup_metrics(rollup_full_fixture),
        {
            "private_dirty_mb": 40.0,
            "private_clean_mb": 8.0,
            "shared_clean_mb": 32.0,
            "pss_mb": 60.0,
            "pss_file_mb": 20.0,
            "file_pmd_mapped_mb": 6.0,
            "anon_huge_pages_mb": 2.0,
        },
    )
    rollup_partial_fixture = (
        "Pss:               12288 kB\n"
        "Private_Dirty:      4096 kB\n"
        "Shared_Clean:       6144 kB\n"
    )
    check(
        "smaps_rollup: absent older-kernel keys return None",
        lambda: parse_smaps_rollup_metrics(rollup_partial_fixture),
        {
            "private_dirty_mb": 4.0,
            "private_clean_mb": None,
            "shared_clean_mb": 6.0,
            "pss_mb": 12.0,
            "pss_file_mb": None,
            "file_pmd_mapped_mb": None,
            "anon_huge_pages_mb": None,
        },
    )
    check(
        "smaps_rollup: missing pid returns all None without error",
        lambda: read_proc_smaps_rollup_metrics(999999999),
        {
            "private_dirty_mb": None,
            "private_clean_mb": None,
            "shared_clean_mb": None,
            "pss_mb": None,
            "pss_file_mb": None,
            "file_pmd_mapped_mb": None,
            "anon_huge_pages_mb": None,
        },
    )

    # 2. Sample summarization (including no-GPU null VRAM and smaps_rollup stats).
    sample_summary = summarize_phase_samples(
        samples=[
            {
                "rss_mb": 100.0,
                "private_dirty_mb": 50.0,
                "private_clean_mb": 4.0,
                "shared_clean_mb": 20.0,
                "pss_mb": 70.0,
                "pss_file_mb": 10.0,
                "file_pmd_mapped_mb": None,
                "anon_huge_pages_mb": 2.0,
                "vram_mb": None,
                "vram_source": None,
                "threads": 10,
                "fds_total": 40,
                "cpu_pct": None,
            },
            {
                "rss_mb": 200.0,
                "private_dirty_mb": 60.0,
                "private_clean_mb": 6.0,
                "shared_clean_mb": 24.0,
                "pss_mb": 90.0,
                "pss_file_mb": 14.0,
                "file_pmd_mapped_mb": None,
                "anon_huge_pages_mb": 4.0,
                "vram_mb": None,
                "vram_source": None,
                "threads": 12,
                "fds_total": 45,
                "cpu_pct": 1.0,
            },
        ],
        end_smaps={"heap_mb": 15.0, "anon_mb": 25.0, "pipewire_memfd_mb": 2.0},
        end_fds={"fds_total": 44, "pipewire_memfd_count": 1, "nvidia_dev_fds": 0},
        duration_s=15.0,
        settle_s=10.0,
    )
    check("summary: rss stats", lambda: sample_summary["rss_mb"], {"avg": 150.0, "p95": 200.0, "max": 200.0, "end": 200.0})
    check("summary: pss stats", lambda: sample_summary["pss_mb"], {"avg": 80.0, "max": 90.0, "end": 90.0})
    check(
        "summary: smaps_rollup extra end stats preserve None",
        lambda: {k: sample_summary[k] for k in SMAPS_ROLLUP_EXTRA_KEYS if k != "pss_mb"},
        {
            "private_clean_mb": {"end": 6.0},
            "shared_clean_mb": {"end": 24.0},
            "pss_file_mb": {"end": 14.0},
            "file_pmd_mapped_mb": {"end": None},
            "anon_huge_pages_mb": {"end": 4.0},
        },
    )
    check("summary: no GPU VRAM is null", lambda: sample_summary["vram_mb"], {"avg": None, "max": None, "end": None})
    check("summary: fds max includes live sample max", lambda: sample_summary["fds_total"], {"max": 45, "end": 44})
    check("summary: single cpu_pct ignores None", lambda: sample_summary["cpu_pct"], {"avg": 1.0, "max": 1.0})

    # 3. JSON schema round-trip & recovery delta math.
    base = _make_synthetic_report("v0.4.0", timestamp_utc="2026-12-01T10:00:00+00:00")
    roundtrip = deserialize_report(serialize_report(base))
    check("json round-trip matches", lambda: roundtrip == base, True)
    check(
        "recovery delta: post_voice_vs_idle_delta rss_mb",
        lambda: base["recovery_deltas"]["post_voice_vs_idle_delta"]["rss_mb"],
        2.0,
    )
    check(
        "recovery delta: post_full_disconnect_vs_idle_delta rss_mb",
        lambda: base["recovery_deltas"]["post_full_disconnect_vs_idle_delta"]["rss_mb"],
        3.0,
    )
    check(
        "recovery delta: post_local_share_vs_voice_delta rss_mb",
        lambda: base["recovery_deltas"]["post_local_share_vs_voice_delta"]["rss_mb"],
        2.0,
    )
    check(
        "recovery delta: post_remote_share_vs_voice_delta rss_mb",
        lambda: base["recovery_deltas"]["post_remote_share_vs_voice_delta"]["rss_mb"],
        1.0,
    )
    no_gpu = _make_synthetic_report("v0.4.0-nogpu", idle_vram=None, skip=["post_voice_call"])
    check(
        "recovery delta: skipped endpoint yields None",
        lambda: no_gpu["recovery_deltas"]["post_voice_vs_idle_delta"],
        None,
    )
    check(
        "recovery delta: null VRAM stays None",
        lambda: no_gpu["recovery_deltas"]["post_full_disconnect_vs_idle_delta"]["vram_mb"],
        None,
    )

    # 4. Shutdown budget check.
    check("shutdown check: <= 5000ms PASS", lambda: compute_shutdown_check(base["phases"]["app_shutdown"])["status"], "PASS")
    hung = _make_synthetic_report("v0.4.1-hung", shutdown_ms=5400.0)
    check("shutdown check: > 5000ms FAIL", lambda: compute_shutdown_check(hung["phases"]["app_shutdown"])["status"], "FAIL")

    # 5. Diff classification (PASS / WARN / REGRESSION) + VRAM N/A handling.
    diff_pass = compare_reports(base, _make_synthetic_report("v0.4.0-same"))
    check("diff: identical is PASS", lambda: diff_pass["overall"], "PASS")

    diff_warn = compare_reports(base, _make_synthetic_report("v0.4.1-warn", idle_rss=205.0))
    check("diff: +15 MB idle RSS is WARN", lambda: diff_warn["overall"], "WARN")

    diff_reg = compare_reports(
        base,
        _make_synthetic_report("v0.4.1-reg", idle_rss=230.0, idle_cpu=3.5, idle_threads=27, shutdown_ms=5200.0),
    )
    check("diff: multiple regressions detected", lambda: diff_reg["overall"], "REGRESSION")
    check(
        "diff: shutdown > 5000ms flagged REGRESSION",
        lambda: next(r["status"] for r in diff_reg["rows"] if r["section"] == "app_shutdown"),
        "REGRESSION",
    )
    check(
        "diff: idle CPU +2.8 pp flagged REGRESSION",
        lambda: next(
            r["status"] for r in diff_reg["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "cpu_pct.avg"
        ),
        "REGRESSION",
    )
    check(
        "diff: threads +5 flagged REGRESSION",
        lambda: next(
            r["status"] for r in diff_reg["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "threads.end"
        ),
        "REGRESSION",
    )
    diff_nogpu = compare_reports(base, no_gpu)
    check(
        "diff: missing VRAM side is N/A, not regression",
        lambda: next(
            r["status"] for r in diff_nogpu["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "vram_mb.max"
        ),
        "N/A",
    )

    # 5b. Backward-compatible comparison against a v0.4.2-shaped baseline lacking smaps_rollup keys.
    v042_fixture = json.loads(serialize_report(_make_synthetic_report("v0.4.2")))
    for p_obj in v042_fixture["phases"].values():
        if isinstance(p_obj, dict):
            for extra_key in SMAPS_ROLLUP_EXTRA_KEYS:
                p_obj.pop(extra_key, None)
    for d_obj in v042_fixture["recovery_deltas"].values():
        if isinstance(d_obj, dict):
            for extra_key in SMAPS_ROLLUP_EXTRA_KEYS:
                d_obj.pop(extra_key, None)
    cur_with_rollup = _make_synthetic_report("v0.4.4-dev")
    diff_compat = compare_reports(v042_fixture, cur_with_rollup)
    compat_md = format_comparison_markdown(diff_compat)
    check("compat diff vs v0.4.2: overall stays PASS", lambda: diff_compat["overall"], "PASS")
    check(
        "compat diff vs v0.4.2: all new smaps_rollup rows are N/A",
        lambda: all(
            r["status"] == "N/A" and r["base"] is None
            for r in diff_compat["rows"]
            if r["metric"].split(".")[0] in SMAPS_ROLLUP_EXTRA_KEYS
        ),
        True,
    )
    check(
        "compat diff vs v0.4.2: heap_plus_anon_mb row is gated PASS with 65.0 MB",
        lambda: next(
            (r["base"], r["current"], r["status"])
            for r in diff_compat["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "heap_plus_anon_mb"
        ),
        (65.0, 65.0, "PASS"),
    )
    check(
        "compat diff markdown surfaces smaps_rollup and heap_plus_anon_mb",
        lambda: all(
            token in compat_md
            for token in (
                "`pss_mb.end`",
                "`private_clean_mb.end`",
                "`shared_clean_mb.end`",
                "`pss_file_mb.end`",
                "`file_pmd_mapped_mb.end`",
                "`anon_huge_pages_mb.end`",
                "`heap_plus_anon_mb`",
                "| PASS |",
                "| N/A |",
            )
        ),
        True,
    )

    # 6. Markdown rendering.
    md = format_report_markdown(base, diff_reg)
    check(
        "markdown report contains provenance, phases, deltas, rollup breakdown, shutdown, comparison",
        lambda: all(
            token in md
            for token in (
                "# Ratrix Performance Baseline — v0.4.0",
                "## Provenance & Environment",
                "`logged_in_idle`",
                "`post_full_disconnect_vs_idle_delta`",
                "## `smaps_rollup` & Diagnostic Breakdown (Informational)",
                "heap_plus_anon_mb",
                "## Shutdown Check",
                "## Comparison: v0.4.0 -> v0.4.1-reg",
                "REGRESSION",
            )
        ),
        True,
    )

    # 7. --skip-phases parsing.
    check(
        "skip-phases: trims whitespace and deduplicates",
        lambda: parse_skip_phases(" logged_out_idle, voice_call_encrypted ,logged_out_idle, "),
        ["logged_out_idle", "voice_call_encrypted"],
    )

    def _expect_skip_error(raw: str) -> bool:
        try:
            parse_skip_phases(raw)
        except BaselineError:
            return True
        return False

    check("skip-phases: rejects unknown phase", lambda: _expect_skip_error("bogus_phase"), True)
    check("skip-phases: rejects skipping all 10", lambda: _expect_skip_error(",".join(PHASE_NAMES)), True)

    # 8. Binary marker chunk boundary scan + --diff CLI + --update-history ordering.
    with tempfile.TemporaryDirectory(prefix="ratrix-perf-baseline-test-") as td:
        tmp = Path(td)
        fake_bin = tmp / "ratrix"
        fake_bin.write_bytes(b"X" * 10 + NVENC_BINARY_MARKER + b"Y" * 5 + VAAPI_BINARY_MARKER + b"Z")
        check(
            "binary markers: found across tiny chunk boundary",
            lambda: detect_binary_markers(fake_bin, chunk_size=16),
            {NVENC_BINARY_MARKER: True, VAAPI_BINARY_MARKER: True},
        )

        baselines_dir = tmp / "baselines"
        baselines_dir.mkdir()
        for ver, ts, sd in [
            ("v0.5.0", "2027-01-10T00:00:00+00:00", 390.0),
            ("v0.4.10", "2027-01-05T00:00:00+00:00", 410.0),
            ("v0.4.1", "2026-12-25T00:00:00+00:00", 5200.0),
            ("v0.4.1-rc1", "2026-12-22T00:00:00+00:00", 440.0),
            ("v0.4.0", "2026-12-19T00:00:00+00:00", 420.0),
        ]:
            (baselines_dir / f"{ver}.json").write_text(
                serialize_report(_make_synthetic_report(ver, timestamp_utc=ts, shutdown_ms=sd)),
                encoding="utf-8",
            )
        (baselines_dir / "reg.json").write_text(
            serialize_report(_make_synthetic_report("v0.4.9", idle_rss=240.0)),
            encoding="utf-8",
        )
        (baselines_dir / "warn.json").write_text(
            serialize_report(_make_synthetic_report("v0.4.8", idle_rss=205.0)),
            encoding="utf-8",
        )

        # CLI exit codes for --diff (capture stdout so --self-test output stays concise)
        def _quiet_diff(a: str, b: str, fail_flag: bool) -> int:
            with contextlib.redirect_stdout(io.StringIO()):
                return run_diff(a, b, fail_flag)

        check(
            "cli --diff: PASS returns 0",
            lambda: _quiet_diff(str(baselines_dir / "v0.4.0.json"), str(baselines_dir / "v0.4.0.json"), True),
            0,
        )
        check(
            "cli --diff: WARN with --fail-on-regression returns 0",
            lambda: _quiet_diff(str(baselines_dir / "v0.4.0.json"), str(baselines_dir / "warn.json"), True),
            0,
        )
        check(
            "cli --diff: REGRESSION with --fail-on-regression returns 2",
            lambda: _quiet_diff(str(baselines_dir / "v0.4.0.json"), str(baselines_dir / "reg.json"), True),
            2,
        )
        check(
            "cli --diff: REGRESSION without flag returns 0",
            lambda: _quiet_diff(str(baselines_dir / "v0.4.0.json"), str(baselines_dir / "reg.json"), False),
            0,
        )

        history_path = update_history(baselines_dir)
        history_text = history_path.read_text(encoding="utf-8")
        order_positions = [
            history_text.index(f"| `{v}` |")
            for v in ("v0.4.0", "v0.4.1-rc1", "v0.4.1", "v0.4.10", "v0.5.0")
        ]
        check("update-history: semver ordering", lambda: order_positions == sorted(order_positions), True)
        check("update-history: marks hung shutdown FAIL", lambda: "5200 ms (FAIL)" in history_text, True)
        check("update-history: writes parent HISTORY.md", lambda: history_path == tmp / "HISTORY.md", True)

        # 9. --local-stack CLI parsing, banner, peer lifecycle, VRAM isolation, and cleanup.
        check(
            "cli: --local-stack flags parse cleanly",
            lambda: (lambda a: (a.local_stack, a.peer_binary, a.keep_store, a.keep_stack))(
                parse_args([
                    "--launch", str(fake_bin),
                    "--local-stack",
                    "--peer-binary", str(fake_bin),
                    "--keep-store",
                    "--keep-stack",
                ])
            ),
            (True, str(fake_bin), True, True),
        )

        def _expect_cli_error(argv: List[str]) -> bool:
            try:
                with contextlib.redirect_stderr(io.StringIO()):
                    parse_args(argv)
            except SystemExit as exc:
                return exc.code != 0
            return False

        check(
            "cli: --local-stack requires --launch or --attach",
            lambda: _expect_cli_error(["--diff", "a.json", "b.json", "--local-stack"]),
            True,
        )
        check(
            "cli: --peer-binary requires --local-stack",
            lambda: _expect_cli_error(["--launch", str(fake_bin), "--peer-binary", str(fake_bin)]),
            True,
        )
        check(
            "cli: --keep-stack requires --local-stack",
            lambda: _expect_cli_error(["--launch", str(fake_bin), "--keep-stack"]),
            True,
        )

        # Two Ratrix PIDs in nvidia-smi output must never sum; strictly primary_pid.
        primary_pid, peer_pid = 1111, 2222
        two_proc_compute = f"{primary_pid}, 120\n{peer_pid}, 340\n"
        two_proc_pmon = (
            "# gpu   pid   type   sm  mem  enc  dec  jpg  ofa   fb  ccpm  command\n"
            f"  0  {primary_pid}   G    -    -    -    -    -    -   95     0  ratrix\n"
            f"  0  {peer_pid}   G    -    -    -    -    -    -  280     0  ratrix\n"
        )
        two_proc_query_pids = (
            "GPU 00000000:01:00.0\n    Processes\n"
            f"        Process ID                        : {primary_pid}\n"
            "            Used GPU Memory               : 88 MiB\n"
            f"        Process ID                        : {peer_pid}\n"
            "            Used GPU Memory               : 260 MiB\n"
        )

        def _make_nv_runner(mapping: Dict[str, str]) -> Callable[[Sequence[str]], Optional[str]]:
            def _run(nv_args: Sequence[str]) -> Optional[str]:
                for needle, body in mapping.items():
                    if any(needle in part for part in nv_args):
                        return body
                return None
            return _run

        check(
            "vram isolation: compute-apps returns only primary_pid",
            lambda: mem_probe.collect_gpu(
                primary_pid, _make_nv_runner({"compute-apps": two_proc_compute})
            )["process_vram_mib"],
            120.0,
        )
        check(
            "vram isolation: pmon returns only primary_pid",
            lambda: mem_probe.collect_gpu(
                primary_pid, _make_nv_runner({"compute-apps": "", "pmon": two_proc_pmon})
            )["process_vram_mib"],
            95.0,
        )
        check(
            "vram isolation: query-pids returns only primary_pid",
            lambda: mem_probe.collect_gpu(
                primary_pid, _make_nv_runner({"compute-apps": "", "PIDS": two_proc_query_pids})
            )["process_vram_mib"],
            88.0,
        )

        class _FakeStack:
            def __init__(self) -> None:
                self.runtime = "docker"
                self.homeserver_url = "http://127.0.0.1:8008"
                self.livekit_url = "ws://127.0.0.1:7880"
                self.jwt_service_url = "http://127.0.0.1:8088"
                self.started_containers = ["ratrix-test-continuwuity-x", "ratrix-test-livekit-x"]
                self.layout = {"manifest_path": tmp / "stack_manifest.json"}
                self.accounts = {
                    "alice": {"username": "alice", "password": "pw1", "user_id": "@alice:localhost"},
                    "bob": {"username": "bob", "password": "pw2", "user_id": "@bob:localhost"},
                }
                self.rooms = {"encrypted_room_id": "!enc:localhost"}
                self.started = False
                self.torn_down = False

            def start(self) -> None:
                self.started = True

            def teardown(self) -> None:
                self.torn_down = True

        class _FakeProc:
            def __init__(self, pid: int, *, hang: bool = False) -> None:
                self.pid = pid
                self.hang = hang
                self.terminated = False
                self.killed = False
                self.waited = False
                self.returncode: Optional[int] = None

            def poll(self) -> Optional[int]:
                return self.returncode

            def terminate(self) -> None:
                self.terminated = True
                if not self.hang:
                    self.returncode = -15

            def kill(self) -> None:
                self.killed = True
                self.returncode = -9

            def wait(self, timeout: Optional[float] = None) -> int:
                self.waited = True
                if self.hang and not self.killed:
                    raise subprocess.TimeoutExpired(cmd="fake", timeout=timeout or 0)
                return 0 if self.returncode is None else self.returncode

        banner_stack = _FakeStack()
        banner = format_local_stack_banner(banner_stack, primary_store_dir="/tmp/primary-store")
        check(
            "local-stack banner includes URL, both accounts, and E2EE room",
            lambda: all(
                tok in banner
                for tok in (
                    "http://127.0.0.1:8008",
                    "alice",
                    "pw1",
                    "@alice:localhost",
                    "bob",
                    "pw2",
                    "@bob:localhost",
                    "Ratrix Local Encrypted",
                    "!enc:localhost",
                    "/tmp/primary-store",
                )
            ),
            True,
        )

        # Full mocked --local-stack run verifying peer spawns ONLY for Phase 7 and exits before Phase 8.
        def _run_mocked_local_stack(
            *,
            interrupt_in_p7: bool = False,
            keep_stack: bool = False,
            keep_store: bool = False,
            attach_only: bool = False,
            skip_p7: bool = False,
        ) -> Dict[str, Any]:
            st = _FakeStack()
            events: List[str] = []
            created_dirs: List[Path] = []
            launched_procs: List[Tuple[str, _FakeProc, Optional[Dict[str, str]]]] = []
            out_dir = tmp / f"ls-out-{interrupt_in_p7}-{keep_stack}-{keep_store}-{attach_only}-{skip_p7}"

            def _make_xdg(prefix: str) -> Tuple[Path, Dict[str, str]]:
                d = Path(tempfile.mkdtemp(prefix=prefix, dir=str(tmp))).resolve()
                created_dirs.append(d)
                env = local_test_stack.build_isolated_xdg_env(d)
                Path(env["RATRIX_STORE_DIR"]).mkdir(parents=True, exist_ok=True)
                return d, env

            def _fake_launch(binary: str, store_dir: Optional[str], extra_args: Sequence[str], *, env_override: Optional[Dict[str, str]] = None) -> Tuple[_FakeProc, Path]:
                idx = len(launched_procs)
                proc = _FakeProc(1000 + idx)
                role = "peer" if (attach_only or idx >= 1) else "primary"
                events.append(f"launch:{role}")
                launched_procs.append((role, proc, env_override))
                return proc, Path(binary)

            def _fake_sample(spec: PhaseSpec, pid: int, **kwargs: Any) -> Dict[str, Any]:
                peer_alive = [p.poll() is None for r, p, _ in launched_procs if r == "peer"]
                events.append(f"sample:{spec.name}:pid={pid}:peer_alive={peer_alive}")
                if interrupt_in_p7 and spec.name == "remote_share_1080p60":
                    raise KeyboardInterrupt
                return _make_synthetic_phase()

            def _fake_shutdown(spec: PhaseSpec, pid: int, proc: Any) -> Dict[str, Any]:
                events.append(f"shutdown:{pid}")
                if proc is not None:
                    proc.returncode = 0
                return {"status": "completed", "trigger": "sigterm", "shutdown_ms": 250.0, "exit_code": 0, "budget_ms": 5000.0, "hung": False, "timed_out": False}

            def _fake_prov(**kw: Any) -> Dict[str, Any]:
                return {
                    "version": kw["version"],
                    "git_commit": "deadbeef0000",
                    "git_dirty": False,
                    "timestamp_utc": "2026-12-19T12:00:00+00:00",
                    "mode": "attach" if kw["attach_mode"] else "launch",
                    "binary_path": str(fake_bin),
                    "binary_sha256": "0" * 64,
                    "binary_size_mb": 42.0,
                    "nvenc_compiled": True,
                    "vaapi_compiled": True,
                    "os": "Test Linux",
                    "kernel": "6.12.0",
                    "cpu": "Test CPU",
                    "gpu": "Test GPU",
                    "driver_version": "570.00",
                    "session_type": "wayland (KDE)",
                    "local_stack": kw["local_stack"],
                    "peer_on_same_host": kw["peer_on_same_host"],
                    "extra_args": [],
                }

            argv = ["--output-dir", str(out_dir), "--version", "v0.4.0-ls", "--local-stack"]
            if attach_only:
                argv += ["--attach", str(os.getpid()), "--peer-binary", str(fake_bin)]
            else:
                argv += ["--launch", str(fake_bin)]
            if keep_stack:
                argv.append("--keep-stack")
            if keep_store:
                argv.append("--keep-store")
            if skip_p7:
                argv += ["--skip-phases", "remote_share_1080p60"]

            with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
                rc = run_capture(
                    parse_args(argv),
                    _stack_factory=lambda: st,
                    _launch_fn=_fake_launch,
                    _xdg_factory=_make_xdg,
                    _sample_phase_fn=_fake_sample,
                    _shutdown_phase_fn=_fake_shutdown,
                    _provenance_fn=_fake_prov,
                )
            rep_path = out_dir / "v0.4.0-ls.json"
            rep = load_report(rep_path) if rep_path.exists() else None
            return {
                "rc": rc,
                "stack": st,
                "events": events,
                "created_dirs": created_dirs,
                "launched": launched_procs,
                "report": rep,
            }

        ls_ok = _run_mocked_local_stack()
        peer_envs = [e for r, _p, e in ls_ok["launched"] if r == "peer"]
        primary_envs = [e for r, _p, e in ls_ok["launched"] if r == "primary"]
        check("local-stack run: exits 0", lambda: ls_ok["rc"], 0)
        check(
            "local-stack run: peer absent in P1-P6, alive in P7+P8, closed before post_remote_share",
            lambda: (
                "sample:post_local_share:pid=1000:peer_alive=[]" in ls_ok["events"]
                and "sample:remote_share_1080p60:pid=1000:peer_alive=[True]" in ls_ok["events"]
                and "sample:remote_share_stopped_watching:pid=1000:peer_alive=[True]" in ls_ok["events"]
                and "sample:post_remote_share:pid=1000:peer_alive=[False]" in ls_ok["events"]
            ),
            True,
        )
        check(
            "local-stack run: primary and peer use distinct isolated RATRIX_STORE_DIR",
            lambda: (
                len(primary_envs) == 1
                and len(peer_envs) == 1
                and primary_envs[0]["RATRIX_STORE_DIR"] != peer_envs[0]["RATRIX_STORE_DIR"]
            ),
            True,
        )
        check(
            "local-stack run: records local_stack and peer_on_same_host provenance",
            lambda: (
                ls_ok["report"]["provenance"]["local_stack"],
                ls_ok["report"]["provenance"]["peer_on_same_host"],
            ),
            (True, True),
        )
        check(
            "local-stack run: tears down stack and removes temp store dirs by default",
            lambda: (
                ls_ok["stack"].started
                and ls_ok["stack"].torn_down
                and all(not d.exists() for d in ls_ok["created_dirs"])
            ),
            True,
        )

        ls_abort = _run_mocked_local_stack(interrupt_in_p7=True)
        check(
            "local-stack interrupt: closes peer & primary, tears down stack, removes temp dirs",
            lambda: (
                ls_abort["rc"] == 130
                and all(p.terminated and p.waited for _r, p, _e in ls_abort["launched"])
                and ls_abort["stack"].torn_down
                and all(not d.exists() for d in ls_abort["created_dirs"])
            ),
            True,
        )

        ls_keep = _run_mocked_local_stack(keep_stack=True, keep_store=True)
        check(
            "local-stack keep flags: keeps stack and temp store dirs",
            lambda: (
                ls_keep["rc"] == 0
                and not ls_keep["stack"].torn_down
                and all(d.exists() for d in ls_keep["created_dirs"])
            ),
            True,
        )

        def _expect_attach_peer_error() -> bool:
            try:
                run_capture(
                    parse_args(["--attach", str(os.getpid()), "--local-stack"]),
                    _stack_factory=lambda: _FakeStack(),
                )
            except BaselineError:
                return True
            return False

        check(
            "local-stack attach: requires --peer-binary unless Phase 7 is skipped",
            _expect_attach_peer_error,
            True,
        )
        ls_skip_p7 = _run_mocked_local_stack(attach_only=True, skip_p7=True)
        check(
            "local-stack attach with P7 skipped: never launches peer and peer_on_same_host=False",
            lambda: (
                ls_skip_p7["rc"] == 0
                and len(ls_skip_p7["launched"]) == 0
                and ls_skip_p7["report"]["provenance"]["peer_on_same_host"] is False
            ),
            True,
        )

        # Hung peer escalates terminate -> kill + wait.
        hung_peer = _FakeProc(9999, hang=True)
        with contextlib.redirect_stdout(io.StringIO()):
            forced, code = stop_process_gracefully(hung_peer, label="peer", timeout_s=0.05)
        check(
            "stop_process_gracefully: escalates hung peer to SIGKILL and reaps",
            lambda: (forced, code, hung_peer.terminated, hung_peer.killed, hung_peer.waited),
            (True, -9, True, True, True),
        )

        # Auto-detection JSONL tailer: foreign PID ignored, malformed/partial lines tolerated.
        auto_dir = Path(td) / "auto-state"
        auto_dir.mkdir(parents=True, exist_ok=True)
        state_file = auto_dir / "state.jsonl"
        tailer = PerfStateTailer(state_file, primary_pid=101)
        def _ev(pid_val: int, **kw: Any) -> str:
            base_ev = {
                "schema_v": 1,
                "ts_ms": 1,
                "pid": pid_val,
                "auth": "logged_out",
                "sync": "offline",
                "call": "idle",
                "active_room_encrypted": False,
                "local_share_active": False,
                "local_share_res": None,
                "local_share_fps": None,
                "remote_video_published_count": 0,
                "remote_video_subscribed_count": 0,
                "remote_video_attached_count": 0,
                "fullscreen": False,
                "popout_active": False,
                "shutting_down": False,
            }
            base_ev.update(kw)
            return json.dumps(base_ev) + "\n"

        state_file.write_text(
            "{malformed\n" + _ev(202, auth="logged_in") + _ev(101, auth="logged_out")[:-2],
            encoding="utf-8",
        )
        check("auto tailer: ignores malformed, foreign pid, and partial trailing line", lambda: (tailer.poll(), tailer.valid_event_count), ([], 0))
        with state_file.open("a", encoding="utf-8") as fh:
            fh.write("}\n")
        polled = tailer.poll()
        check(
            "auto tailer: completes previously partial line for primary pid",
            lambda: (len(polled), tailer.valid_event_count, tailer.latest_state.get("auth") if tailer.latest_state else None),
            (1, 1, "logged_out"),
        )

        # Terminal width clamping + non-TTY dedupe.
        long_msg = "X" * 160
        check(
            "status line: clamps strictly to cols - 1 across 80/100/120 cols",
            lambda: all(
                len(_format_status_line(long_msg, cols)) <= cols - 1
                and _format_status_line(long_msg, cols).endswith("…")
                for cols in (80, 100, 120)
            ),
            True,
        )
        non_tty_buf = io.StringIO()
        non_tty_printer = _StatusLinePrinter(non_tty_buf, is_tty=False, columns=80)
        non_tty_printer.update("phase 1 waiting")
        non_tty_printer.update("phase 1 waiting")
        non_tty_printer.update("phase 1 still waiting")
        non_tty_printer.finish("phase 1 done")
        check(
            "status line: non-TTY deduplicates repeated identical lines",
            lambda: non_tty_buf.getvalue().splitlines(),
            ["phase 1 waiting", "phase 1 still waiting", "phase 1 done"],
        )

        # Deterministic 11-phase auto replay: stopped_watching requires BOTH video & audio unsubscribed
        # while remote_video_published_count > 0.
        def _replay_phase_matches() -> bool:
            completed: set[str] = set()
            seq = [
                ("logged_out_idle", {"auth": "logged_out"}),
                ("logged_in_idle", {"auth": "logged_in", "sync": "syncing", "call": "idle"}),
                ("voice_call_encrypted", {"auth": "logged_in", "sync": "syncing", "call": "connected", "active_room_encrypted": True}),
                ("post_voice_call", {"auth": "logged_in", "sync": "syncing", "call": "idle"}),
                ("local_share_1080p60", {"auth": "logged_in", "sync": "syncing", "call": "connected", "active_room_encrypted": True, "local_share_active": True, "local_share_res": "1080p", "local_share_fps": 60}),
                ("post_local_share", {"auth": "logged_in", "sync": "syncing", "call": "connected", "active_room_encrypted": True, "local_share_active": False}),
                ("remote_share_1080p60", {"auth": "logged_in", "sync": "syncing", "call": "connected", "active_room_encrypted": True, "remote_video_published_count": 1, "remote_video_subscribed_count": 1, "remote_video_attached_count": 1, "remote_audio_published_count": 1, "remote_audio_subscribed_count": 1}),
                ("remote_share_stopped_watching", {"auth": "logged_in", "sync": "syncing", "call": "connected", "active_room_encrypted": True, "remote_video_published_count": 1, "remote_video_subscribed_count": 0, "remote_video_attached_count": 0, "remote_audio_published_count": 1, "remote_audio_subscribed_count": 0}),
                ("post_remote_share", {"auth": "logged_in", "sync": "syncing", "call": "connected", "active_room_encrypted": True, "remote_video_published_count": 0, "remote_video_subscribed_count": 0, "remote_video_attached_count": 0, "remote_audio_published_count": 0, "remote_audio_subscribed_count": 0}),
                ("post_full_disconnect", {"auth": "logged_in", "sync": "syncing", "call": "idle", "in_tray": False}),
                ("closed_to_tray", {"auth": "logged_in", "sync": "syncing", "call": "idle", "in_tray": True}),
                ("reopened_from_tray", {"auth": "logged_in", "sync": "syncing", "call": "idle", "in_tray": False}),
                ("app_shutdown", {"auth": "logged_in", "sync": "syncing", "call": "idle", "shutting_down": True}),
            ]
            for name, st in seq:
                if not phase_matches_state(name, st, completed):
                    return False
                if name == "remote_share_stopped_watching":
                    audio_still_sub = dict(st, remote_audio_subscribed_count=1)
                    if phase_matches_state(name, audio_still_sub, completed):
                        return False
                if name == "logged_in_idle":
                    if phase_matches_state(name, dict(st, in_tray=True), completed):
                        return False
                if name == "reopened_from_tray":
                    if phase_matches_state(name, dict(st, in_tray=True), completed):
                        return False
                    if phase_matches_state(name, st, completed - {"closed_to_tray"}):
                        return False
                completed.add(name)
            return True

        check(
            "auto 13-phase predicates: tray hide/reopen & stopped_watching validate in_tray and prerequisites",
            _replay_phase_matches,
            True,
        )

        # Flicker resets debounce timer.
        flicker_file = auto_dir / "flicker.jsonl"
        flicker_tailer = PerfStateTailer(flicker_file, primary_pid=303)
        flicker_clock = [0.0]
        flicker_steps = [
            (0.0, _ev(303, auth="logged_out")),
            (1.0, _ev(303, auth="discovering")),
            (1.5, _ev(303, auth="logged_out")),
            (2.5, None),
            (3.1, None),
        ]
        flicker_idx = [0]

        def _flicker_sleep(dt_s: float) -> None:
            flicker_clock[0] += dt_s
            while flicker_idx[0] < len(flicker_steps) and flicker_clock[0] >= flicker_steps[flicker_idx[0]][0]:
                payload = flicker_steps[flicker_idx[0]][1]
                if payload:
                    with flicker_file.open("a", encoding="utf-8") as fh:
                        fh.write(payload)
                flicker_idx[0] += 1

        _flicker_sleep(0.0)
        flicker_res = wait_for_phase_auto(
            PHASE_BY_NAME["logged_out_idle"],
            flicker_tailer,
            303,
            None,
            set(),
            set(),
            debounce_s=1.5,
            poll_interval_s=0.5,
            _clock_fn=lambda: flicker_clock[0],
            _sleep_fn=_flicker_sleep,
            _is_alive_fn=lambda _p, _pr: (True, None),
            _key_poll_fn=lambda _t: None,
            _emit_status=False,
        )
        check(
            "auto debounce: flicker resets timer until state stays stable 1.5s",
            lambda: (flicker_res[0], flicker_clock[0] >= 3.0),
            ("ready", True),
        )

        # Fallback when no state file arrives inside startup grace window.
        missing_tailer = PerfStateTailer(auto_dir / "missing.jsonl", primary_pid=404)
        fb_clock = [0.0]
        fb_res = wait_for_phase_auto(
            PHASE_BY_NAME["logged_out_idle"],
            missing_tailer,
            404,
            None,
            set(),
            set(),
            startup_grace_s=2.0,
            poll_interval_s=0.5,
            allow_startup_fallback=True,
            _clock_fn=lambda: fb_clock[0],
            _sleep_fn=lambda dt_s: fb_clock.__setitem__(0, fb_clock[0] + dt_s),
            _is_alive_fn=lambda _p, _pr: (True, None),
            _key_poll_fn=lambda _t: None,
            _emit_status=False,
        )
        check(
            "auto fallback: missing telemetry falls back to manual after grace window",
            lambda: fb_res,
            ("fallback_manual", None),
        )

        # Early process exit/crash surfaces exited cleanly with last observed state.
        crash_file = auto_dir / "crash.jsonl"
        crash_file.write_text(_ev(505, auth="logged_in", sync="connecting"), encoding="utf-8")
        crash_tailer = PerfStateTailer(crash_file, primary_pid=505)
        crash_res = wait_for_phase_auto(
            PHASE_BY_NAME["logged_in_idle"],
            crash_tailer,
            505,
            None,
            set(),
            set(),
            poll_interval_s=0.1,
            _is_alive_fn=lambda _p, _pr: (False, 139),
            _key_poll_fn=lambda _t: None,
            _emit_status=False,
        )
        check(
            "auto crash: early exit reports exited code and retains last state",
            lambda: (crash_res, crash_tailer.latest_state.get("sync") if crash_tailer.latest_state else None),
            (("exited", 139), "connecting"),
        )

        # Peer env strips RATRIX_PERF_STATE_FILE even when caller sets it.
        prev_outer_env = os.environ.get(PERF_STATE_FILE_ENV)
        os.environ[PERF_STATE_FILE_ENV] = "/tmp/outer-state.jsonl"
        try:
            peer_envs_seen: List[Dict[str, str]] = []

            def _capture_env_launch(binary: str, store_dir: Optional[str], extra_args: Sequence[str], *, env_override: Optional[Dict[str, str]] = None) -> Tuple[Any, Path]:
                peer_envs_seen.append(dict(env_override or {}))
                return _FakeProc(8000 + len(peer_envs_seen)), Path("/bin/true")

            with contextlib.redirect_stdout(io.StringIO()):
                run_capture(
                    parse_args([
                        "--launch", "/bin/true",
                        "--local-stack",
                        "--manual",
                        "--output-dir", str(Path(td) / "peer-strip-out"),
                        "--skip-phases",
                        "logged_out_idle,logged_in_idle,voice_call_encrypted,post_voice_call,local_share_1080p60,post_local_share,post_remote_share,post_full_disconnect,app_shutdown",
                    ]),
                    _stack_factory=lambda: _FakeStack(),
                    _launch_fn=_capture_env_launch,
                    _xdg_factory=lambda pref: (Path(tempfile.mkdtemp(prefix=pref, dir=td)), {"RATRIX_STORE_DIR": str(Path(td) / f"{pref}store")}),
                    _sample_phase_fn=lambda **_kw: _make_synthetic_phase(),
                    _shutdown_phase_fn=lambda *_a, **_kw: {"status": "skipped"},
                    _provenance_fn=lambda **kw: {
                        "version": "test",
                        "binary_path": str(kw.get("binary_path")),
                        "attach_mode": kw.get("attach_mode"),
                        "local_stack": kw.get("local_stack"),
                        "peer_on_same_host": kw.get("peer_on_same_host"),
                    },
                )
            check(
                "peer env: strips RATRIX_PERF_STATE_FILE from Phase 7 @bob peer",
                lambda: len(peer_envs_seen) == 2 and PERF_STATE_FILE_ENV not in peer_envs_seen[1],
                True,
            )
        finally:
            if prev_outer_env is None:
                os.environ.pop(PERF_STATE_FILE_ENV, None)
            else:
                os.environ[PERF_STATE_FILE_ENV] = prev_outer_env

        # Clean file-cache RSS downgrade vs legacy v0.4.2 vs true dirty/PSS leak.
        cmp_base = _make_synthetic_report("base", idle_rss=200.0)
        cmp_base["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 130.0, "max": 132.0, "end": 130.0}
        cmp_base["phases"]["logged_in_idle"]["pss_file_mb"] = {"end": 30.0}

        cmp_file_cache = _make_synthetic_report("file-cache", idle_rss=240.0)
        cmp_file_cache["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 140.0, "max": 142.0, "end": 140.0}
        cmp_file_cache["phases"]["logged_in_idle"]["pss_file_mb"] = {"end": 65.0}
        fc_diff = compare_reports(cmp_base, cmp_file_cache)
        fc_row = next(r for r in fc_diff["rows"] if r["section"] == "logged_in_idle" and r["metric"] == "rss_mb.end")
        check(
            "compare: clean file-cache-only RSS jump downgrades to WARN (file-cache-only)",
            lambda: (fc_row["status"], fc_row.get("note"), fc_diff["overall"]),
            ("WARN", "file-cache-only", "WARN"),
        )

        # Legacy v0.4.2-shaped base without smaps_rollup extra keys keeps strict REGRESSION.
        cmp_legacy = _make_synthetic_report("v0.4.2", idle_rss=200.0)
        del cmp_legacy["phases"]["logged_in_idle"]["pss_mb"]
        del cmp_legacy["phases"]["logged_in_idle"]["pss_file_mb"]
        leg_diff = compare_reports(cmp_legacy, cmp_file_cache)
        leg_row = next(r for r in leg_diff["rows"] if r["section"] == "logged_in_idle" and r["metric"] == "rss_mb.end")
        check(
            "compare: legacy v0.4.2-shaped report keeps strict RSS REGRESSION",
            lambda: (leg_row["status"], leg_diff["overall"]),
            ("REGRESSION", "REGRESSION"),
        )

        # Real private_dirty_mb leak stays REGRESSION even if pss_file_mb grew.
        cmp_dirty = _make_synthetic_report("dirty-leak", idle_rss=240.0)
        cmp_dirty["phases"]["logged_in_idle"]["private_dirty_mb"] = {"avg": 90.0, "max": 91.0, "end": 90.0}
        cmp_dirty["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 140.0, "max": 142.0, "end": 140.0}
        cmp_dirty["phases"]["logged_in_idle"]["pss_file_mb"] = {"end": 70.0}
        dirty_diff = compare_reports(cmp_base, cmp_dirty)
        dirty_row = next(r for r in dirty_diff["rows"] if r["section"] == "logged_in_idle" and r["metric"] == "rss_mb.end")
        check(
            "compare: real private_dirty_mb leak keeps RSS REGRESSION",
            lambda: (dirty_row["status"], dirty_diff["overall"]),
            ("REGRESSION", "REGRESSION"),
        )

        # Real pss_mb jump exceeding both abs and pct thresholds stays REGRESSION.
        cmp_pss = _make_synthetic_report("pss-leak", idle_rss=240.0)
        cmp_pss["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 165.0, "max": 166.0, "end": 165.0}
        cmp_pss["phases"]["logged_in_idle"]["pss_file_mb"] = {"end": 70.0}
        pss_diff = compare_reports(cmp_base, cmp_pss)
        pss_row = next(r for r in pss_diff["rows"] if r["section"] == "logged_in_idle" and r["metric"] == "rss_mb.end")
        check(
            "compare: real pss_mb jump keeps RSS REGRESSION",
            lambda: (pss_row["status"], pss_diff["overall"]),
            ("REGRESSION", "REGRESSION"),
        )

        # Kernel PrivClean -> PrivDirty shift with flat total private + passing PSS/HPA downgrades to INFO.
        shift_base = _make_synthetic_report("shift-base", idle_rss=200.0)
        shift_base["phases"]["logged_in_idle"]["private_dirty_mb"] = {"avg": 60.0, "max": 61.0, "end": 60.0}
        shift_base["phases"]["logged_in_idle"]["private_clean_mb"] = {"end": 50.0}
        shift_base["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 130.0, "max": 131.0, "end": 130.0}
        shift_base["phases"]["logged_in_idle"]["heap_mb"] = {"end": 25.0}
        shift_base["phases"]["logged_in_idle"]["anon_mb"] = {"end": 35.0}

        shift_cur = _make_synthetic_report("shift-cur", idle_rss=200.0)
        shift_cur["phases"]["logged_in_idle"]["private_dirty_mb"] = {"avg": 92.0, "max": 93.0, "end": 92.0}
        shift_cur["phases"]["logged_in_idle"]["private_clean_mb"] = {"end": 20.0}
        shift_cur["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 132.0, "max": 133.0, "end": 132.0}
        shift_cur["phases"]["logged_in_idle"]["heap_mb"] = {"end": 25.0}
        shift_cur["phases"]["logged_in_idle"]["anon_mb"] = {"end": 36.0}
        shift_diff = compare_reports(shift_base, shift_cur)
        shift_pd_row = next(
            r for r in shift_diff["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "private_dirty_mb.end"
        )
        check(
            "compare: PrivClean->PrivDirty shift downgrades to INFO (priv-clean-shift)",
            lambda: (shift_pd_row["status"], shift_pd_row.get("note"), shift_diff["overall"]),
            ("INFO", "priv-clean-shift", "PASS"),
        )

        # Real Private_Dirty growth where total private increases > +15 MB stays REGRESSION.
        leak_cur = _make_synthetic_report("leak-cur", idle_rss=200.0)
        leak_cur["phases"]["logged_in_idle"]["private_dirty_mb"] = {"avg": 92.0, "max": 93.0, "end": 92.0}
        leak_cur["phases"]["logged_in_idle"]["private_clean_mb"] = {"end": 48.0}
        leak_cur["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 132.0, "max": 133.0, "end": 132.0}
        leak_cur["phases"]["logged_in_idle"]["heap_mb"] = {"end": 25.0}
        leak_cur["phases"]["logged_in_idle"]["anon_mb"] = {"end": 36.0}
        leak_diff = compare_reports(shift_base, leak_cur)
        leak_pd_row = next(
            r for r in leak_diff["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "private_dirty_mb.end"
        )
        check(
            "compare: real Private_Dirty growth (total private > +15 MB) stays REGRESSION",
            lambda: (leak_pd_row["status"], leak_diff["overall"]),
            ("REGRESSION", "REGRESSION"),
        )

        # Missing remote_share_stopped_watching in v0.4.2-shaped base renders N/A cleanly (no regression).
        cmp_with_sw = _make_synthetic_report("v0.4.5", idle_rss=200.0)
        cmp_with_sw["phases"]["remote_share_stopped_watching"] = _make_synthetic_phase(rss_avg=205.0)
        cmp_without_sw = _make_synthetic_report("v0.4.2", idle_rss=200.0)
        sw_diff = compare_reports(cmp_without_sw, cmp_with_sw)
        sw_rows = [r for r in sw_diff["rows"] if r["section"] == "remote_share_stopped_watching"]
        check(
            "compare: missing remote_share_stopped_watching in legacy base is N/A without regression",
            lambda: (len(sw_rows) == 1, sw_rows[0]["status"], sw_rows[0].get("note"), sw_diff["overall"]),
            (True, "N/A", "missing-in-base", "PASS"),
        )

        # 13-phase schema, tray VRAM 0.0 teardown semantics, and backward-compatible compare vs 11-phase base.
        check(
            "schema: 13 phases with closed_to_tray (11), reopened_from_tray (12), app_shutdown (13)",
            lambda: (
                len(PHASES),
                PHASE_BY_NAME["closed_to_tray"].index,
                PHASE_BY_NAME["closed_to_tray"].settle_before_sample,
                PHASE_BY_NAME["reopened_from_tray"].index,
                PHASE_BY_NAME["reopened_from_tray"].settle_before_sample,
                PHASE_BY_NAME["app_shutdown"].index,
            ),
            (13, 11, True, 12, True, 13),
        )

        tray_zero_summary = summarize_phase_samples(
            samples=[
                {
                    "rss_mb": 90.0,
                    "private_dirty_mb": 20.0,
                    "private_clean_mb": 4.0,
                    "shared_clean_mb": 16.0,
                    "pss_mb": 50.0,
                    "pss_file_mb": 10.0,
                    "file_pmd_mapped_mb": 0.0,
                    "anon_huge_pages_mb": 0.0,
                    "vram_mb": None,
                    "vram_source": None,
                    "threads": 14,
                    "fds_total": 50,
                    "cpu_pct": 0.1,
                }
            ],
            end_smaps={"heap_mb": 10.0, "anon_mb": 10.0, "pipewire_memfd_mb": 0.0},
            end_fds={"fds_total": 50, "pipewire_memfd_count": 0, "nvidia_dev_fds": 0},
            duration_s=5.0,
            settle_s=5.0,
            missing_vram_is_zero=True,
        )
        check(
            "tray vram teardown: missing_vram_is_zero records 0.0 instead of None",
            lambda: tray_zero_summary["vram_mb"],
            {"avg": 0.0, "max": 0.0, "end": 0.0},
        )

        rep_13_gpu = _make_synthetic_report("v0.4.14-gpu", idle_vram=60.0)
        rep_13_gpu["phases"]["closed_to_tray"] = _make_synthetic_phase(
            rss_avg=85.0, pd_end=20.0, vram_avg=None, nv_fds=0, cpu_avg=0.1
        )
        rep_13_gpu["phases"]["reopened_from_tray"] = _make_synthetic_phase(
            rss_avg=191.0, pd_end=60.5, vram_avg=60.0, nv_fds=4, cpu_avg=0.7
        )
        apply_tray_vram_teardown(rep_13_gpu["phases"])
        rep_13_gpu["recovery_deltas"] = compute_recovery_deltas(rep_13_gpu["phases"])
        check(
            "tray vram teardown: apply_tray_vram_teardown zeros VRAM when GPU active earlier",
            lambda: (
                rep_13_gpu["phases"]["closed_to_tray"]["vram_mb"]["end"],
                rep_13_gpu["recovery_deltas"]["closed_to_tray_vs_post_disconnect_delta"]["vram_mb"],
                rep_13_gpu["recovery_deltas"]["reopened_from_tray_vs_idle_delta"]["rss_mb"],
            ),
            (0.0, -60.0, 1.0),
        )

        rep_13_nogpu = _make_synthetic_report("v0.4.14-nogpu", idle_vram=None)
        rep_13_nogpu["phases"]["closed_to_tray"] = _make_synthetic_phase(
            rss_avg=85.0, pd_end=20.0, vram_avg=None, nv_fds=0, cpu_avg=0.1
        )
        apply_tray_vram_teardown(rep_13_nogpu["phases"])
        check(
            "tray vram teardown: stays None when no GPU telemetry existed in earlier phases",
            lambda: rep_13_nogpu["phases"]["closed_to_tray"]["vram_mb"]["end"],
            None,
        )

        rep_11_base = _make_synthetic_report("v0.4.13-base", idle_vram=60.0)
        rep_11_base["phases"].pop("closed_to_tray", None)
        rep_11_base["phases"].pop("reopened_from_tray", None)
        diff_13_vs_11 = compare_reports(rep_11_base, rep_13_gpu)
        tray_diff_rows = {
            r["section"]: (r["status"], r.get("note"))
            for r in diff_13_vs_11["rows"]
            if r["section"] in ("closed_to_tray", "reopened_from_tray")
        }
        check(
            "compare: 13-phase report vs older 11-phase base marks tray phases N/A (missing-in-base) with PASS",
            lambda: (diff_13_vs_11["overall"], tray_diff_rows),
            (
                "PASS",
                {
                    "closed_to_tray": ("N/A", "missing-in-base"),
                    "reopened_from_tray": ("N/A", "missing-in-base"),
                },
            ),
        )

    failed = [(name, detail) for name, ok, detail in results if not ok]
    for name, detail in failed:
        print(f"[perf_baseline --self-test] FAIL {name}: {detail}", file=sys.stderr)
    print(f"[perf_baseline --self-test] {len(results) - len(failed)}/{len(results)} checks passed")
    return 1 if failed else 0


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    try:
        if args.diff:
            return run_diff(args.diff[0], args.diff[1], args.fail_on_regression)
        if args.update_history and not (args.launch or args.attach is not None):
            out_dir = Path(args.output_dir)
            history_path = update_history(out_dir, Path(args.history_out) if args.history_out else None)
            print(f"Updated history: {history_path}")
            return 0
        return run_capture(args)
    except BaselineError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        return 130


if __name__ == "__main__":
    raise SystemExit(main())
