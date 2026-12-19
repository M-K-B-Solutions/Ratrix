#!/usr/bin/env python3
"""Live runtime, Sliding Sync, NVENC, and screenshare telemetry audit for Ratrix.

Uses Python 3 standard library only. Launches Ratrix with RUST_LOG=info, parses
startup/Sliding Sync/NVENC/screenshare logs, samples CPU %, RSS MB, open FDs,
thread count, PipeWire nodes, and NVIDIA GPU encoder/decoder/VRAM metrics every
0.5s, performs clean teardown + post-exit checks, and writes metrics.csv,
ratrix.log, and report.json into /tmp/ratrix-audit-<timestamp>/.
"""

from __future__ import annotations

import argparse
import copy
import csv
import datetime as dt
import json
import os
import re
import shutil
import signal
import statistics
import subprocess
import sys
import tempfile
import threading
import time
import traceback
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


CLK_TCK = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100
ANSI_ESCAPE_RE = re.compile(r"\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])")
SCREENSHARE_AUDIO_PW_NODE = "ratrix-screenshare-audio"
VOICE_NOTE_MIC_PW_NODE = "ratrix-voice-note-mic"

ENCODER_FATAL_RE = re.compile(
    r"(?i)(?:publish_screenshare_video failed|nvenc[^.\n]*fail(?:ed|ure)?|"
    r"encoder[^.\n]*fatal|failed initializing[^.\n]*encoder|"
    r"openh264[^.\n]*(?:error|fail)|hardware encoder[^.\n]*crash)"
)
ENCODER_FALLBACK_RE = re.compile(
    r"(?i)(?:software fallback|coerced persisted rtc prefs|falling back to software encoder)"
)
VOICE_NOTE_ACTIVITY_RE = re.compile(
    r"(?i)(?:ratrix-voice-note-mic|send_voice_note|voice-note\.wav|voice_note_recorded|VoiceNoteRecorder)"
)
VOICE_NOTE_ERROR_RE = re.compile(
    r"(?i)(?:PipeWire voice-note stream entered Error state|"
    r"Voice note startup task failed|send_voice_note[^.\n]*(?:fail|error))"
)

INTERACTIVE_STATES: Tuple[str, ...] = (
    "BOOTING",
    "SYNCING",
    "READY_WAIT_CALL",
    "CONNECTING_CALL",
    "IN_CALL_WAIT_SHARE",
    "PORTAL_PICKING",
    "SHARING_SAMPLING",
    "WAIT_STOP_SHARE",
    "POST_SHARE_SAMPLING",
    "TEARDOWN",
)
STATE_INDEX: Dict[str, int] = {name: idx for idx, name in enumerate(INTERACTIVE_STATES)}
SMAPS_HEADER_RE = re.compile(r"^[0-9a-fA-F]+-[0-9a-fA-F]+\s+\S+\s+[0-9a-fA-F]+\s+\S+\s+\d+")

REDACT_PATTERNS: List[Tuple[re.Pattern[str], str]] = [
    (
        re.compile(
            r'(?i)("?(?:access_token|refresh_token|jwt|password|authorization)"?\s*:\s*")([^"]*)(")'
        ),
        r"\1[REDACTED]\3",
    ),
    (
        re.compile(r"(?i)(authorization\s*[:=]\s*[\"']?Bearer\s+)([^\s\"',;}\]&]+)"),
        r"\1[REDACTED]",
    ),
    (
        re.compile(r"(?i)\b(Bearer\s+)([A-Za-z0-9._~+/=-]{4,})"),
        r"\1[REDACTED]",
    ),
    (
        re.compile(
            r"(?i)\b(access_token|refresh_token|jwt|password|authorization)(\s*[:=]\s*[\"']?)(?!Bearer\b)([^\s\"',;}\]&]+)"
        ),
        r"\1\2[REDACTED]",
    ),
    (
        re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*"),
        "[REDACTED_JWT]",
    ),
]


def strip_ansi(text: str) -> str:
    return ANSI_ESCAPE_RE.sub("", text)


def redact_line(text: str) -> str:
    out = text
    for pat, repl in REDACT_PATTERNS:
        out = pat.sub(repl, out)
    return out


def evaluate_rtc_log_checks(
    *,
    parsed_snapshot: Dict[str, Any],
) -> List[Dict[str, Any]]:
    """Fail the scorecard if RTC/E2EE key-exchange or ratrix_rtc/ratrix_media ERROR lines appear."""
    out: List[Dict[str, Any]] = []

    def emit(name: str, passed: bool, detail: str, required: bool = True) -> None:
        out.append(
            {
                "name": name,
                "status": "PASS" if passed else ("FAIL" if required else "INFO"),
                "required": required,
                "detail": detail,
            }
        )

    malformed = list(parsed_snapshot.get("malformed_rtc_encryption_keys_errors") or [])
    emit(
        "rtc_no_malformed_encryption_keys",
        len(malformed) == 0,
        f"malformed_rtc_encryption_keys={len(malformed)}"
        + (f" ({malformed[0][:100]})" if malformed else ""),
    )

    rejected = list(parsed_snapshot.get("rejected_rtc_encryption_keys_errors") or [])
    emit(
        "rtc_no_rejected_encryption_keys",
        len(rejected) == 0,
        f"rejected_rtc_encryption_keys={len(rejected)}"
        + (f" ({rejected[0][:100]})" if rejected else ""),
    )

    rtc_media_errs = list(parsed_snapshot.get("rtc_media_error_lines") or [])
    emit(
        "rtc_media_zero_error_lines",
        len(rtc_media_errs) == 0,
        f"rtc_media_error_lines={len(rtc_media_errs)}"
        + (f" ({rtc_media_errs[0][:100]})" if rtc_media_errs else ""),
    )

    return out


def evaluate_v031_checks(
    *,
    parsed_snapshot: Dict[str, Any],
) -> List[Dict[str, Any]]:
    """Evaluate v0.3.1 typing TTL, unread divider, mic profile republish, restore & ring checks."""
    out: List[Dict[str, Any]] = []

    def emit(name: str, passed: bool, detail: str, required: bool = True) -> None:
        out.append(
            {
                "name": name,
                "status": "PASS" if passed else ("FAIL" if required else "INFO"),
                "required": required,
                "detail": detail,
            }
        )

    typing_events = list(parsed_snapshot.get("typing_notice_sent_events") or [])
    active_typing = [ev for ev in typing_events if ev.get("typing") is not False]
    if active_typing:
        bad_ttl = [
            ev
            for ev in active_typing
            if ev.get("timeout_ms") is None or int(ev["timeout_ms"]) <= 5000
        ]
        emit(
            "v031_typing_notice_ttl_gt_5s",
            len(bad_ttl) == 0,
            f"active_typing={len(active_typing)}, bad_ttl={len(bad_ttl)}",
        )

    divider_events = list(parsed_snapshot.get("unread_divider_frozen_events") or [])
    if divider_events:
        bad_divider = [
            ev for ev in divider_events if ev.get("has_remote_after_last_read") is not True
        ]
        emit(
            "v031_unread_divider_remote_only",
            len(bad_divider) == 0,
            f"divider_events={len(divider_events)}, false_own_only={len(bad_divider)}",
        )

    mic_repubs = list(parsed_snapshot.get("mic_profile_republished_events") or [])
    if mic_repubs:
        emit(
            "v031_mic_profile_republished",
            True,
            f"republish_events={len(mic_repubs)}",
        )

    restores = list(parsed_snapshot.get("session_auto_restored_events") or [])
    if restores:
        valid_restores = [ev for ev in restores if ev.get("user_id") and ev.get("device_id")]
        emit(
            "v031_session_auto_restored",
            len(valid_restores) == len(restores),
            f"restored={len(valid_restores)}/{len(restores)}",
        )

    rings = list(parsed_snapshot.get("incoming_call_ring_events") or [])
    if rings:
        valid_rings = [ev for ev in rings if ev.get("room_id") and ev.get("caller")]
        emit(
            "v031_incoming_call_ring",
            len(valid_rings) == len(rings),
            f"rings={len(valid_rings)}/{len(rings)}",
        )

    return out


def parse_bracket_list(line: str, key: str) -> List[str]:
    m = re.search(rf"\b{re.escape(key)}\s*=\s*\[", line)
    if not m:
        return []
    start = m.end()
    depth = 1
    in_quotes = False
    quote_char = ""
    end = start
    while end < len(line) and depth > 0:
        ch = line[end]
        if in_quotes:
            if ch == quote_char and (end == 0 or line[end - 1] != "\\"):
                in_quotes = False
        else:
            if ch in ('"', "'"):
                in_quotes = True
                quote_char = ch
            elif ch == "[":
                depth += 1
            elif ch == "]":
                depth -= 1
                if depth == 0:
                    break
        end += 1
    inner = line[start:end].strip()
    if not inner:
        return []
    items: List[str] = []
    cur: List[str] = []
    b_depth = 0
    in_q = False
    q_ch = ""
    for i, ch in enumerate(inner):
        if in_q:
            cur.append(ch)
            if ch == q_ch and (i == 0 or inner[i - 1] != "\\"):
                in_q = False
        else:
            if ch in ('"', "'"):
                in_q = True
                q_ch = ch
                cur.append(ch)
            elif ch == "[":
                b_depth += 1
                cur.append(ch)
            elif ch == "]":
                b_depth = max(0, b_depth - 1)
                cur.append(ch)
            elif ch == "," and b_depth == 0:
                tok = "".join(cur).strip().strip('"').strip("'")
                if tok:
                    items.append(tok)
                cur = []
            else:
                cur.append(ch)
    tail = "".join(cur).strip().strip('"').strip("'")
    if tail:
        items.append(tail)
    return items


def read_proc_rss_mb(pid: int) -> Optional[float]:
    try:
        text = Path(f"/proc/{pid}/status").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    for line in text.splitlines():
        if line.startswith("VmRSS:"):
            parts = line.split()
            if len(parts) >= 2:
                try:
                    return int(parts[1]) / 1024.0
                except ValueError:
                    return None
    return None


def read_proc_threads(pid: int) -> Optional[int]:
    try:
        return len(os.listdir(f"/proc/{pid}/task"))
    except OSError:
        return None


def read_proc_fds(pid: int) -> Optional[int]:
    try:
        return len(os.listdir(f"/proc/{pid}/fd"))
    except OSError:
        return None


def _parse_smaps_kb(line: str) -> Optional[int]:
    parts = line.split()
    if len(parts) < 2:
        return None
    try:
        return int(parts[1])
    except ValueError:
        return None


def parse_smaps_text(text: str) -> Dict[str, Dict[str, int]]:
    result: Dict[str, Dict[str, int]] = {}
    current_mapping: Optional[str] = None
    for raw_line in text.splitlines():
        line = raw_line.strip()
        if not line:
            continue
        if SMAPS_HEADER_RE.match(line):
            parts = line.split(None, 5)
            mapping = parts[5].strip() if len(parts) >= 6 and parts[5].strip() else "[anon]"
            current_mapping = mapping
            if current_mapping not in result:
                result[current_mapping] = {"rss_kb": 0, "vsz_kb": 0}
        elif current_mapping is not None:
            if line.startswith("Rss:"):
                kb = _parse_smaps_kb(line)
                if kb is not None:
                    result[current_mapping]["rss_kb"] += kb
            elif line.startswith("Size:"):
                kb = _parse_smaps_kb(line)
                if kb is not None:
                    result[current_mapping]["vsz_kb"] += kb
    return result


def snapshot_smaps(pid: int) -> Dict[str, Dict[str, int]]:
    try:
        text = Path(f"/proc/{pid}/smaps").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return {}
    return parse_smaps_text(text)


def _categorize_fd_target(target: str) -> str:
    if target.startswith("socket:["):
        return "socket"
    if target.startswith("pipe:["):
        return "pipe"
    return target


def snapshot_fds(pid: int) -> Dict[str, Any]:
    fd_dir = Path(f"/proc/{pid}/fd")
    try:
        names = os.listdir(fd_dir)
    except OSError:
        return {"total": 0, "by_category": {}}

    by_category: Dict[str, int] = {}
    total = 0
    for name in names:
        try:
            target = os.readlink(fd_dir / name)
        except OSError:
            continue
        cat = _categorize_fd_target(target)
        by_category[cat] = by_category.get(cat, 0) + 1
        total += 1
    return {"total": total, "by_category": by_category}


def diff_smaps(
    snap_a: Dict[str, Dict[str, int]],
    snap_b: Dict[str, Dict[str, int]],
) -> Dict[str, Any]:
    all_mappings = set(snap_a.keys()) | set(snap_b.keys())
    entries: List[Tuple[float, float, str]] = []
    pipewire_memfd_delta_kb = 0
    for mapping in all_mappings:
        a_vals = snap_a.get(mapping, {})
        b_vals = snap_b.get(mapping, {})
        d_rss_kb = b_vals.get("rss_kb", 0) - a_vals.get("rss_kb", 0)
        d_vsz_kb = b_vals.get("vsz_kb", 0) - a_vals.get("vsz_kb", 0)
        if d_rss_kb == 0 and d_vsz_kb == 0:
            continue
        d_rss_mb = round(d_rss_kb / 1024.0, 3)
        d_vsz_mb = round(d_vsz_kb / 1024.0, 3)
        entries.append((d_rss_mb, d_vsz_mb, mapping))
        low = mapping.lower()
        if "pipewire" in low or "memfd" in low:
            pipewire_memfd_delta_kb += d_rss_kb

    entries.sort(key=lambda item: (item[0], item[1], item[2]), reverse=True)
    return {
        "entries": entries,
        "pipewire_memfd_delta_mb": round(pipewire_memfd_delta_kb / 1024.0, 3),
    }


def diff_fds(fd_a: Dict[str, Any], fd_b: Dict[str, Any]) -> Dict[str, Any]:
    delta_total = int(fd_b.get("total", 0)) - int(fd_a.get("total", 0))
    cats_a: Dict[str, int] = fd_a.get("by_category", {})
    cats_b: Dict[str, int] = fd_b.get("by_category", {})
    all_cats = set(cats_a.keys()) | set(cats_b.keys())
    entries: List[Tuple[int, str]] = []
    for cat in all_cats:
        d_cnt = int(cats_b.get(cat, 0)) - int(cats_a.get(cat, 0))
        if d_cnt == 0:
            continue
        entries.append((d_cnt, cat))
    entries.sort(key=lambda item: (item[0], item[1]), reverse=True)
    return {
        "delta_total": delta_total,
        "entries": entries,
    }


def read_proc_cpu_ticks(pid: int) -> Optional[int]:
    try:
        text = Path(f"/proc/{pid}/stat").read_text(encoding="utf-8", errors="replace")
    except OSError:
        return None
    rparen = text.rfind(")")
    if rparen == -1:
        return None
    fields = text[rparen + 2 :].split()
    # fields[11] = utime, fields[12] = stime (0-indexed after state)
    if len(fields) <= 12:
        return None
    try:
        return int(fields[11]) + int(fields[12])
    except ValueError:
        return None


def parse_pipewire_ratrix_nodes(text: str, pid: Optional[int]) -> Dict[str, Any]:
    """Parse `pw-cli ls Node` output into total and v0.3.0-specific Ratrix PipeWire node counts."""
    total_nodes = 0
    screenshare_audio_nodes = 0
    voice_note_mic_nodes = 0
    node_names: List[str] = []
    cur_id: Optional[str] = None
    cur_props: Dict[str, str] = {}

    def flush() -> None:
        nonlocal total_nodes, screenshare_audio_nodes, voice_note_mic_nodes
        if cur_id is None:
            return
        haystack = " ".join(
            [
                cur_props.get("node.name", ""),
                cur_props.get("node.description", ""),
                cur_props.get("application.name", ""),
                cur_props.get("media.name", ""),
            ]
        ).lower()
        pid_match = pid is not None and cur_props.get("application.process.id", "") == str(pid)
        is_ss_audio = SCREENSHARE_AUDIO_PW_NODE in haystack
        is_vn_mic = VOICE_NOTE_MIC_PW_NODE in haystack
        kw_match = "ratrix" in haystack or is_ss_audio or is_vn_mic
        if pid_match or kw_match:
            total_nodes += 1
            if is_ss_audio:
                screenshare_audio_nodes += 1
            if is_vn_mic:
                voice_note_mic_nodes += 1
            label = (
                cur_props.get("node.name")
                or cur_props.get("node.description")
                or cur_props.get("application.name")
                or f"node-{cur_id}"
            )
            node_names.append(label)

    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("id "):
            flush()
            cur_id = line.split(",", 1)[0].replace("id ", "").strip()
            cur_props = {}
        elif "=" in line and cur_id is not None:
            k, v = line.split("=", 1)
            cur_props[k.strip()] = v.strip().strip('"')
    flush()
    return {
        "total_nodes": total_nodes,
        "screenshare_audio_nodes": screenshare_audio_nodes,
        "voice_note_mic_nodes": voice_note_mic_nodes,
        "node_names": node_names,
    }


def inspect_pipewire_ratrix_nodes(pid: Optional[int]) -> Optional[Dict[str, Any]]:
    if shutil.which("pw-cli") is None:
        return None
    try:
        res = subprocess.run(
            ["pw-cli", "ls", "Node"],
            capture_output=True,
            text=True,
            timeout=2.0,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if res.returncode != 0:
        return None
    return parse_pipewire_ratrix_nodes(res.stdout, pid)


def count_pipewire_ratrix_nodes(pid: Optional[int]) -> Optional[int]:
    info = inspect_pipewire_ratrix_nodes(pid)
    if info is None:
        return None
    return int(info["total_nodes"])


def sample_nvidia_smi() -> Tuple[Optional[float], Optional[float], Optional[float], Optional[float]]:
    if shutil.which("nvidia-smi") is None:
        return None, None, None, None
    try:
        res = subprocess.run(
            [
                "nvidia-smi",
                "--query-gpu=utilization.gpu,utilization.encoder,utilization.decoder,memory.used",
                "--format=csv,noheader,nounits",
            ],
            capture_output=True,
            text=True,
            timeout=2.0,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None, None, None, None
    if res.returncode != 0 or not res.stdout.strip():
        return None, None, None, None

    first_line = res.stdout.strip().splitlines()[0]
    parts = [p.strip() for p in first_line.split(",")]
    if len(parts) < 4:
        return None, None, None, None

    def to_opt(s: str) -> Optional[float]:
        if s in ("", "N/A", "[N/A]", "Not Supported"):
            return None
        try:
            return float(s)
        except ValueError:
            return None

    return to_opt(parts[0]), to_opt(parts[1]), to_opt(parts[2]), to_opt(parts[3])


def parse_smaps_rollup_text(text: str) -> Tuple[Optional[float], Optional[float]]:
    pss_kb: Optional[int] = None
    private_dirty_kb: Optional[int] = None
    for line in text.splitlines():
        pss_match = re.match(r"^\s*Pss:\s+(\d+)\s+kB\b", line)
        if pss_match:
            pss_kb = int(pss_match.group(1))
        dirty_match = re.match(r"^\s*Private_Dirty:\s+(\d+)\s+kB\b", line)
        if dirty_match:
            private_dirty_kb = int(dirty_match.group(1))
    pss_mb = round(pss_kb / 1024.0, 2) if pss_kb is not None else None
    private_dirty_mb = (
        round(private_dirty_kb / 1024.0, 2) if private_dirty_kb is not None else None
    )
    return pss_mb, private_dirty_mb


def read_proc_smaps_rollup_mb(pid: int) -> Tuple[Optional[float], Optional[float]]:
    try:
        text = Path(f"/proc/{pid}/smaps_rollup").read_text(
            encoding="utf-8", errors="replace"
        )
    except OSError:
        return None, None
    return parse_smaps_rollup_text(text)


def parse_nvidia_proc_vram_csv(text: str, pid: int) -> Optional[float]:
    for raw_line in text.splitlines():
        parts = [part.strip() for part in raw_line.split(",")]
        if len(parts) < 2 or not parts[0]:
            continue
        try:
            row_pid = int(parts[0])
        except ValueError:
            continue
        if row_pid != pid:
            continue
        raw_mem = (
            parts[1].replace("[", "").replace("]", "").replace("MiB", "").strip()
        )
        if raw_mem in ("", "N/A", "Not Supported"):
            return None
        try:
            return float(raw_mem)
        except ValueError:
            return None
    return None


def sample_nvidia_proc_vram_mb(pid: int) -> Optional[float]:
    if shutil.which("nvidia-smi") is None:
        return None
    try:
        res = subprocess.run(
            [
                "nvidia-smi",
                "--query-compute-apps=pid,used_gpu_memory",
                "--format=csv,noheader,nounits",
            ],
            capture_output=True,
            text=True,
            timeout=2.0,
            check=False,
        )
    except (OSError, subprocess.SubprocessError):
        return None
    if res.returncode != 0:
        return None
    return parse_nvidia_proc_vram_csv(res.stdout, pid)


def nvenc_runtime_backend_satisfied(parsed_snapshot: Dict[str, Any]) -> bool:
    runtime_backends = list(parsed_snapshot.get("runtime_backends") or [])
    if any("Nvenc" in str(backend) for backend in runtime_backends):
        return True
    encoders = list(parsed_snapshot.get("encoders") or [])
    return (
        bool(parsed_snapshot.get("hw_probe_deferred"))
        and not runtime_backends
        and any(
            str(encoder).strip("\"'").startswith("Nvenc[")
            for encoder in encoders
        )
    )


def compute_idle_steady_avg_cpu_pct(samples: List[Dict[str, Any]]) -> Optional[float]:
    """Mean CPU% over steady-state idle samples (elapsed_s >= 2.0s, else second half)."""
    idle_cpu = [
        s["cpu_pct"]
        for s in samples
        if s.get("phase") == "idle" and s.get("cpu_pct") is not None
    ]
    if not idle_cpu:
        return None
    steady = [
        s["cpu_pct"]
        for s in samples
        if s.get("phase") == "idle"
        and s.get("cpu_pct") is not None
        and float(s.get("elapsed_s", 0.0)) >= 2.0
    ]
    if not steady:
        steady = idle_cpu[len(idle_cpu) // 2 :]
    return round(statistics.mean(steady), 2) if steady else None


def evaluate_v040_budget_checks(
    *,
    mode: str,
    summary: Dict[str, Any],
    max_idle_rss_mb: float = 260.0,
    max_idle_private_dirty_mb: float = 85.0,
    max_idle_threads: int = 28,
    max_idle_cpu_pct: float = 2.0,
    max_voice_rss_mb: float = 360.0,
    max_voice_proc_vram_mb: float = 75.0,
    max_sharing_rss_mb: float = 620.0,
    max_sharing_private_dirty_mb: float = 220.0,
) -> List[Dict[str, Any]]:
    out: List[Dict[str, Any]] = []

    def emit(name: str, passed: bool, detail: str) -> None:
        out.append(
            {
                "name": name,
                "status": "PASS" if passed else "FAIL",
                "required": True,
                "detail": detail,
            }
        )

    if mode == "idle":
        peak_rss = summary.get("peak_rss_mb")
        emit(
            "v040_idle_peak_rss_within_budget",
            peak_rss is not None and peak_rss <= max_idle_rss_mb,
            f"peak_rss_mb={peak_rss} <= max_idle_rss_mb={max_idle_rss_mb}",
        )
        peak_pd = summary.get("peak_private_dirty_mb")
        emit(
            "v040_idle_peak_private_dirty_within_budget",
            peak_pd is not None and peak_pd <= max_idle_private_dirty_mb,
            f"peak_private_dirty_mb={peak_pd} <= max_idle_private_dirty_mb={max_idle_private_dirty_mb}",
        )
        peak_threads = summary.get("peak_threads")
        emit(
            "v040_idle_peak_threads_within_budget",
            peak_threads is not None and peak_threads <= max_idle_threads,
            f"peak_threads={peak_threads} <= max_idle_threads={max_idle_threads}",
        )
        avg_cpu = summary.get("idle_steady_avg_cpu_pct")
        if avg_cpu is not None:
            emit(
                "v040_idle_avg_cpu_within_budget",
                avg_cpu <= max_idle_cpu_pct,
                f"idle_steady_avg_cpu_pct={avg_cpu} <= max_idle_cpu_pct={max_idle_cpu_pct}",
            )
        peak_vram = summary.get("peak_proc_vram_mb")
        if peak_vram is not None:
            emit(
                "v040_idle_peak_proc_vram_within_budget",
                peak_vram <= max_voice_proc_vram_mb,
                f"peak_proc_vram_mb={peak_vram} <= max_voice_proc_vram_mb={max_voice_proc_vram_mb}",
            )
    elif mode == "interactive":
        baseline_rss = summary.get("in_call_baseline_rss_mb")
        emit(
            "v040_interactive_voice_baseline_rss_within_budget",
            baseline_rss is not None and baseline_rss <= max_voice_rss_mb,
            f"in_call_baseline_rss_mb={baseline_rss} <= max_voice_rss_mb={max_voice_rss_mb}",
        )
        baseline_vram = summary.get("in_call_baseline_proc_vram_mb")
        if baseline_vram is not None:
            emit(
                "v040_interactive_voice_baseline_proc_vram_within_budget",
                baseline_vram <= max_voice_proc_vram_mb,
                f"in_call_baseline_proc_vram_mb={baseline_vram} <= max_voice_proc_vram_mb={max_voice_proc_vram_mb}",
            )
        sharing_rss = summary.get("sharing_peak_rss_mb")
        if sharing_rss is not None:
            emit(
                "v040_interactive_sharing_peak_rss_within_budget",
                sharing_rss <= max_sharing_rss_mb,
                f"sharing_peak_rss_mb={sharing_rss} <= max_sharing_rss_mb={max_sharing_rss_mb}",
            )
        sharing_pd = summary.get("sharing_peak_private_dirty_mb")
        if sharing_pd is not None:
            emit(
                "v040_interactive_sharing_peak_private_dirty_within_budget",
                sharing_pd <= max_sharing_private_dirty_mb,
                f"sharing_peak_private_dirty_mb={sharing_pd} <= "
                f"max_sharing_private_dirty_mb={max_sharing_private_dirty_mb}",
            )
    return out


def _extract_kv_str(line: str, key: str) -> Optional[str]:
    m = re.search(rf'\b{re.escape(key)}=(?:"([^"]+)"|\'([^\']+)\'|([^\s,]+))', line)
    if not m:
        return None
    return m.group(1) or m.group(2) or m.group(3)


def _extract_kv_int(line: str, key: str) -> Optional[int]:
    m = re.search(rf"\b{re.escape(key)}=(\d+)", line)
    if not m:
        return None
    try:
        return int(m.group(1))
    except ValueError:
        return None


def _extract_kv_bool(line: str, key: str) -> Optional[bool]:
    m = re.search(rf"\b{re.escape(key)}=(true|false)\b", line, re.IGNORECASE)
    if not m:
        return None
    return m.group(1).lower() == "true"


def parse_screenshare_publish_line(
    clean: str, redacted: str, elapsed_s: float
) -> Dict[str, Any]:
    return {
        "elapsed_s": round(elapsed_s, 3),
        "codec": _extract_kv_str(clean, "codec"),
        "fps": _extract_kv_int(clean, "fps"),
        "bitrate_bps": _extract_kv_int(clean, "bitrate_bps"),
        "backend": _extract_kv_str(clean, "backend"),
        "line": redacted,
    }


DEFAULT_POST_SHARE_RSS_TOLERANCE_MB = 95.0
DEFERRED_CUDA_POST_SHARE_RSS_TOLERANCE_MB = 210.0


def resolve_post_share_rss_tolerance_mb(
    explicit_mb: Optional[float], parsed_snapshot: Dict[str, Any]
) -> float:
    """Use an explicit CLI override, else widen to 210 MB when P08 deferred CUDA init to Cycle 1."""
    if explicit_mb is not None:
        return float(explicit_mb)
    if parsed_snapshot.get("hw_probe_deferred") is True:
        return DEFERRED_CUDA_POST_SHARE_RSS_TOLERANCE_MB
    return DEFAULT_POST_SHARE_RSS_TOLERANCE_MB


def evaluate_post_share_rss_recovery(
    in_call_baseline_rss_mb: Optional[float],
    stop_1_rss_mb: Optional[float],
    tolerance_mb: float,
) -> Tuple[bool, Optional[float], str]:
    if in_call_baseline_rss_mb is not None and stop_1_rss_mb is not None:
        cold_init_delta_mb = round(stop_1_rss_mb - in_call_baseline_rss_mb, 2)
        recovered = cold_init_delta_mb <= tolerance_mb
        cmp_op = "<=" if recovered else ">"
        detail = (
            f"stop_1={stop_1_rss_mb} MB, baseline={in_call_baseline_rss_mb} MB, "
            f"cold_init_delta={cold_init_delta_mb} MB {cmp_op} tolerance={tolerance_mb} MB"
        )
        return recovered, cold_init_delta_mb, detail
    detail = f"stop_1={stop_1_rss_mb} MB, baseline={in_call_baseline_rss_mb} MB (missing samples)"
    return False, None, detail


def evaluate_per_cycle_rss_leak(
    cycle_records: List[Dict[str, Any]],
    configured_share_cycles: int,
    tolerance_mb: float,
) -> Tuple[bool, Optional[float], str]:
    cycles_complete = len(cycle_records) >= configured_share_cycles
    per_cycle_delta: Optional[float] = None
    if len(cycle_records) >= 2:
        c1_rss = cycle_records[0].get("post_share_rss_mb")
        cn_rss = cycle_records[-1].get("post_share_rss_mb")
        if c1_rss is not None and cn_rss is not None:
            per_cycle_delta = round((cn_rss - c1_rss) / (len(cycle_records) - 1), 2)
    if per_cycle_delta is not None and cycles_complete:
        ok = per_cycle_delta <= tolerance_mb
        cmp_op = "<=" if ok else ">"
        detail = (
            f"per_cycle_rss_delta={per_cycle_delta} MB {cmp_op} "
            f"tolerance={tolerance_mb} MB "
            f"(cycles={len(cycle_records)}/{configured_share_cycles})"
        )
        return ok, per_cycle_delta, detail
    detail = (
        f"completed_cycles={len(cycle_records)}/{configured_share_cycles}, "
        f"per_cycle_rss_delta={per_cycle_delta}"
    )
    return False, per_cycle_delta, detail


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
    create_dirs: bool = True,
) -> Dict[str, str]:
    """Isolate XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_CACHE_HOME, XDG_STATE_HOME & Ratrix store dirs under xdg_root."""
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
                    f"Refusing non-isolated --xdg-root {candidate}: overlaps user profile {forbidden}"
                )

    if create_dirs:
        for d in (xdg_config, xdg_data, xdg_cache, xdg_state, store_dir, public_cache_dir):
            d.mkdir(parents=True, exist_ok=True)

    env = dict(base_env if base_env is not None else os.environ)
    env["XDG_CONFIG_HOME"] = str(xdg_config)
    env["XDG_DATA_HOME"] = str(xdg_data)
    env["XDG_CACHE_HOME"] = str(xdg_cache)
    env["XDG_STATE_HOME"] = str(xdg_state)
    env["RATRIX_STORE_DIR"] = str(store_dir)
    env["RATRIX_CACHE_DIR"] = str(public_cache_dir)
    return env


def new_parsed_state() -> Dict[str, Any]:
    return {
        "t_hw_caps_s": None,
        "hw_probe_deferred": False,
        "t_sliding_sync_start_s": None,
        "t_first_sync_response_s": None,
        "t_screenshare_stop_completed_s": None,
        "t_shutdown_actor_s": None,
        "decrypt_warning_count": 0,
        "gpus": [],
        "runtime_backends": [],
        "encoders": [],
        "screenshare_publishes": [],
        "nvenc_screenshare_publish_lines": [],
        "screenshare_stop_lines": [],
        "encoder_fatal_errors": [],
        "encoder_fallbacks": [],
        "screenshare_audio_started_events": [],
        "screenshare_audio_stopped_events": [],
        "screenshare_audio_unavailable_events": [],
        "voice_note_events": [],
        "voice_note_errors": [],
        "typing_notice_sent_events": [],
        "unread_divider_frozen_events": [],
        "mic_profile_republished_events": [],
        "session_auto_restored_events": [],
        "incoming_call_ring_events": [],
        "malformed_rtc_encryption_keys_errors": [],
        "rejected_rtc_encryption_keys_errors": [],
        "rtc_media_error_lines": [],
    }


def parse_log_line_into_state(
    clean: str,
    redacted: str,
    elapsed: float,
    parsed: Dict[str, Any],
) -> Dict[str, Any]:
    """Update parsed telemetry state for one log line and return matched transition hints."""
    signals: Dict[str, Any] = {}

    if (
        "Initialized host hardware capabilities (libwebrtc runtime encoder probe deferred)"
        in clean
    ):
        if parsed["t_hw_caps_s"] is None:
            parsed["t_hw_caps_s"] = round(elapsed, 3)
        parsed["gpus"] = parse_bracket_list(clean, "gpus")
        parsed["encoders"] = parse_bracket_list(clean, "encoders")
        parsed["hw_probe_deferred"] = True

    if "Initialized reconciled RTC hardware capabilities" in clean:
        if parsed["t_hw_caps_s"] is None:
            parsed["t_hw_caps_s"] = round(elapsed, 3)
        parsed["gpus"] = parse_bracket_list(clean, "gpus")
        parsed["runtime_backends"] = parse_bracket_list(clean, "runtime_backends")
        parsed["encoders"] = parse_bracket_list(clean, "encoders")

    if (
        "starting native Sliding Sync" in clean
        or "falling back to /sync v2 exclusively" in clean
    ):
        if parsed["t_sliding_sync_start_s"] is None:
            parsed["t_sliding_sync_start_s"] = round(elapsed, 3)
        signals["sync_started"] = True

    if (
        "Initial Matrix sync topology ready" in clean
        or "initial sliding sync" in clean.lower()
    ):
        if parsed["t_first_sync_response_s"] is None:
            parsed["t_first_sync_response_s"] = round(elapsed, 3)
        signals["sync_ready"] = True

    if "LiveKit call join started" in clean:
        signals["call_join_started"] = True

    if "LiveKit room connected" in clean:
        signals["call_connected"] = True

    if "ScreenCast portal session requested" in clean:
        signals["portal_requested"] = True

    if "Failed to decrypt a room event" in clean:
        parsed["decrypt_warning_count"] += 1

    if "Publishing LiveKit screenshare video track" in clean:
        entry = parse_screenshare_publish_line(clean, redacted, elapsed)
        parsed["screenshare_publishes"].append(entry)
        if entry.get("backend") == "Nvenc" or "backend=Nvenc" in clean:
            parsed["nvenc_screenshare_publish_lines"].append(redacted)
        signals["screenshare_published"] = entry

    if "StopScreenshare teardown completed" in clean:
        if parsed["t_screenshare_stop_completed_s"] is None:
            parsed["t_screenshare_stop_completed_s"] = round(elapsed, 3)
        parsed["screenshare_stop_lines"].append(redacted)
        signals["screenshare_stopped"] = True

    if "ratrix-core actor executing ShutdownActor" in clean:
        if parsed["t_shutdown_actor_s"] is None:
            parsed["t_shutdown_actor_s"] = round(elapsed, 3)

    if "screenshare_audio_started" in clean:
        parsed["screenshare_audio_started_events"].append(
            {
                "elapsed_s": round(elapsed, 3),
                "room_id": _extract_kv_str(clean, "room_id"),
                "sample_rate_hz": _extract_kv_int(clean, "sample_rate_hz"),
                "channels": _extract_kv_int(clean, "channels"),
                "line": redacted,
            }
        )

    if "screenshare_audio_stopped" in clean:
        parsed["screenshare_audio_stopped_events"].append(
            {
                "elapsed_s": round(elapsed, 3),
                "room_id": _extract_kv_str(clean, "room_id"),
                "reason": _extract_kv_str(clean, "reason"),
                "line": redacted,
            }
        )

    if "screenshare_audio_unavailable" in clean:
        parsed["screenshare_audio_unavailable_events"].append(redacted)

    if ENCODER_FATAL_RE.search(clean):
        parsed["encoder_fatal_errors"].append(redacted)

    if ENCODER_FALLBACK_RE.search(clean):
        parsed["encoder_fallbacks"].append(redacted)

    if VOICE_NOTE_ERROR_RE.search(clean):
        parsed["voice_note_errors"].append(redacted)
    elif VOICE_NOTE_ACTIVITY_RE.search(clean):
        parsed["voice_note_events"].append(redacted)

    if "typing_notice_sent" in clean:
        parsed["typing_notice_sent_events"].append(
            {
                "elapsed_s": round(elapsed, 3),
                "room_id": _extract_kv_str(clean, "room_id"),
                "typing": _extract_kv_bool(clean, "typing"),
                "timeout_ms": _extract_kv_int(clean, "timeout_ms"),
                "line": redacted,
            }
        )

    if "unread_divider_frozen" in clean:
        parsed["unread_divider_frozen_events"].append(
            {
                "elapsed_s": round(elapsed, 3),
                "room_id": _extract_kv_str(clean, "room_id"),
                "last_read": _extract_kv_str(clean, "last_read"),
                "has_remote_after_last_read": _extract_kv_bool(
                    clean, "has_remote_after_last_read"
                ),
                "line": redacted,
            }
        )

    if "mic_profile_republished" in clean:
        parsed["mic_profile_republished_events"].append(
            {
                "elapsed_s": round(elapsed, 3),
                "profile": _extract_kv_str(clean, "profile"),
                "line": redacted,
            }
        )

    if "session_auto_restored" in clean:
        parsed["session_auto_restored_events"].append(
            {
                "elapsed_s": round(elapsed, 3),
                "user_id": _extract_kv_str(clean, "user_id"),
                "device_id": _extract_kv_str(clean, "device_id"),
                "line": redacted,
            }
        )

    if "incoming_call_ring" in clean:
        parsed["incoming_call_ring_events"].append(
            {
                "elapsed_s": round(elapsed, 3),
                "room_id": _extract_kv_str(clean, "room_id"),
                "caller": _extract_kv_str(clean, "caller"),
                "notification_type": _extract_kv_str(clean, "notification_type"),
                "line": redacted,
            }
        )

    if "Malformed RTC encryption_keys" in clean:
        parsed["malformed_rtc_encryption_keys_errors"].append(redacted)

    if "Rejected RTC encryption_keys" in clean:
        parsed["rejected_rtc_encryption_keys_errors"].append(redacted)

    if "ERROR ratrix_rtc" in clean or "ERROR ratrix_media" in clean:
        parsed["rtc_media_error_lines"].append(redacted)

    return signals


def post_exit_pipewire_clean_passed(
    post_exit_pw_nodes: int, baseline_pw_nodes: Optional[int]
) -> bool:
    return post_exit_pw_nodes == 0 or (
        baseline_pw_nodes is not None and post_exit_pw_nodes <= baseline_pw_nodes
    )


def evaluate_v030_checks(
    *,
    parsed_snapshot: Dict[str, Any],
    post_stop_pw_snapshots: List[Dict[str, Any]],
    post_exit_pw_info: Optional[Dict[str, Any]],
    expect_screenshare_audio: bool,
    expect_voice_note: bool,
    exit_code: Optional[int],
    sent_signal: Optional[int],
) -> List[Dict[str, Any]]:
    """Evaluate v0.3.0 encoder, screenshare-audio, PipeWire teardown, voice-note & ShutdownActor checks."""
    out: List[Dict[str, Any]] = []

    def emit(name: str, passed: bool, detail: str, required: bool = True) -> None:
        out.append(
            {
                "name": name,
                "status": "PASS" if passed else ("FAIL" if required else "INFO"),
                "required": required,
                "detail": detail,
            }
        )

    # 1. Encoder selection / clean software fallback + zero encoder fatal errors
    runtime_backends: List[str] = list(parsed_snapshot.get("runtime_backends") or [])
    encoders: List[str] = list(parsed_snapshot.get("encoders") or [])
    hw_encoders = [e for e in encoders if not e.startswith("Software")]
    has_usable_backend = any(
        any(tok in b for tok in ("Nvenc", "Vaapi", "MediaFoundation", "Software"))
        for b in runtime_backends
    )
    if (
        parsed_snapshot.get("hw_probe_deferred")
        and not runtime_backends
        and any(
            any(tok in str(e) for tok in ("Nvenc", "Vaapi", "MediaFoundation", "Software"))
            for e in encoders
        )
    ):
        has_usable_backend = True
    if parsed_snapshot.get("t_hw_caps_s") is not None:
        enc_mode = (
            f"hardware={hw_encoders}"
            if hw_encoders
            else f"software_fallback={encoders}"
        )
        emit(
            "encoder_capabilities_valid",
            has_usable_backend and len(encoders) > 0,
            f"runtime_backends={runtime_backends}, {enc_mode}",
        )

    fatal_errs: List[str] = list(parsed_snapshot.get("encoder_fatal_errors") or [])
    emit(
        "encoder_zero_fatal_errors",
        len(fatal_errs) == 0,
        f"fatal_encoder_errors={len(fatal_errs)}"
        + (f" ({fatal_errs[0][:100]})" if fatal_errs else ""),
    )

    # 2. Screenshare audio start/stop balance (explicit flag or auto-detected)
    audio_starts = list(parsed_snapshot.get("screenshare_audio_started_events") or [])
    audio_stops = list(parsed_snapshot.get("screenshare_audio_stopped_events") or [])
    audio_unavail = list(parsed_snapshot.get("screenshare_audio_unavailable_events") or [])
    if expect_screenshare_audio or audio_starts or audio_stops:
        balanced = len(audio_starts) == len(audio_stops) and (
            len(audio_starts) >= 1 if expect_screenshare_audio else True
        )
        emit(
            "screenshare_audio_balanced",
            balanced,
            (
                f"started={len(audio_starts)}, stopped={len(audio_stops)}, "
                f"unavailable={len(audio_unavail)}"
            ),
        )

    # 3. Post-stop PipeWire screenshare-audio node teardown
    if post_stop_pw_snapshots:
        max_lingering_ss_audio = max(
            int(s.get("screenshare_audio_nodes", 0)) for s in post_stop_pw_snapshots
        )
        emit(
            "post_stop_pipewire_audio_clean",
            max_lingering_ss_audio == 0,
            f"max_post_stop_{SCREENSHARE_AUDIO_PW_NODE}_nodes={max_lingering_ss_audio} (snapshots={len(post_stop_pw_snapshots)})",
        )

    # 4. Post-exit PipeWire checks specifically for ratrix-screenshare-audio & ratrix-voice-note-mic
    if post_exit_pw_info is not None:
        ss_audio_after = int(post_exit_pw_info.get("screenshare_audio_nodes", 0))
        vn_mic_after = int(post_exit_pw_info.get("voice_note_mic_nodes", 0))
        emit(
            "post_exit_pw_screenshare_audio_clean",
            ss_audio_after == 0,
            f"post_exit_{SCREENSHARE_AUDIO_PW_NODE}_nodes={ss_audio_after}",
        )
        emit(
            "post_exit_pw_voice_note_mic_clean",
            vn_mic_after == 0,
            f"post_exit_{VOICE_NOTE_MIC_PW_NODE}_nodes={vn_mic_after}",
        )

    # 5. Voice-note audit (explicit flag or auto-detected)
    vn_events = list(parsed_snapshot.get("voice_note_events") or [])
    vn_errors = list(parsed_snapshot.get("voice_note_errors") or [])
    if expect_voice_note or vn_events or vn_errors:
        vn_ok = len(vn_errors) == 0 and (len(vn_events) >= 1 if expect_voice_note else True)
        emit(
            "voice_note_audit",
            vn_ok,
            f"events={len(vn_events)}, errors={len(vn_errors)}",
        )

    # 6. Clean ShutdownActor observability
    t_shutdown = parsed_snapshot.get("t_shutdown_actor_s")
    require_shutdown = exit_code == 0 and sent_signal is None
    emit(
        "shutdown_actor_clean",
        t_shutdown is not None,
        (
            f"ShutdownActor logged at t={t_shutdown}s"
            if t_shutdown is not None
            else (
                "ShutdownActor not logged before clean exit"
                if require_shutdown
                else "ShutdownActor not logged (process terminated via signal)"
            )
        ),
        required=require_shutdown,
    )

    return out


def parse_args(argv: Optional[List[str]] = None) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Live runtime, Sliding Sync, NVENC & screenshare audit for Ratrix."
    )
    p.add_argument(
        "--binary",
        default="./target/release/ratrix",
        help="Path to the compiled ratrix binary (default: ./target/release/ratrix)",
    )
    p.add_argument(
        "--build",
        action="store_true",
        help="Run `cargo build --release -p ratrix --locked` before auditing",
    )
    p.add_argument(
        "--mode",
        choices=["idle", "interactive"],
        default="idle",
        help="Audit mode: 'idle' for quick headless/smoke check, 'interactive' for event-driven call/screenshare audit (default: idle)",
    )
    p.add_argument(
        "--idle-secs",
        type=float,
        default=5.0,
        help="Idle sampling duration in seconds when --mode idle (default: 5)",
    )
    p.add_argument(
        "--share-sample-secs",
        type=float,
        default=6.0,
        help="Steady-state sampling duration in seconds once SHARING_SAMPLING begins (default: 6)",
    )
    p.add_argument(
        "--max-wait-secs",
        type=float,
        default=300.0,
        help="Overall safety ceiling in seconds for interactive mode (default: 300)",
    )
    p.add_argument(
        "--interactive-call-secs",
        type=float,
        default=0.0,
        help="DEPRECATED alias: if > 0, activates --mode interactive",
    )
    p.add_argument(
        "--require-nvenc",
        action="store_true",
        help="Assert Nvenc in runtime_backends, Nvenc[H264] in encoders, and active NVENC in interactive mode",
    )
    p.add_argument(
        "--max-sync-secs",
        type=float,
        default=None,
        help="Optional maximum allowed Matrix initial sync duration in seconds",
    )
    p.add_argument(
        "--check-post-share-rss",
        action="store_true",
        default=False,
        help="In --mode interactive, prompt to stop screenshare (staying in call) and sample 3.0s post-stop RSS",
    )
    p.add_argument(
        "--post-share-rss-tolerance-mb",
        type=float,
        default=None,
        help=(
            "Allowed Cycle 1 cold-init RSS delta in MB above in-call baseline after stopping "
            "screenshare (default: 210.0 when the P08 deferred-CUDA probe is active, else 95.0)"
        ),
    )
    p.add_argument(
        "--share-cycles",
        type=int,
        default=1,
        help="Number of Start -> Stop screenshare cycles within the same voice call in --mode interactive (default: 1)",
    )
    p.add_argument(
        "--per-cycle-rss-tolerance-mb",
        type=float,
        default=30.0,
        help="Max allowed average RSS growth in MB per additional screenshare cycle (default: 30.0)",
    )
    p.add_argument(
        "--per-cycle-fd-tolerance",
        type=int,
        default=6,
        help="Max allowed average open FD growth per additional screenshare cycle (default: 6)",
    )
    p.add_argument(
        "--xdg-root",
        default=None,
        help="Isolated XDG root dir (sets XDG_CONFIG_HOME, XDG_DATA_HOME, XDG_CACHE_HOME, XDG_STATE_HOME, RATRIX_STORE_DIR)",
    )
    p.add_argument(
        "--out-dir",
        default=None,
        help="Optional output directory for ratrix.log, metrics.csv, and report.json (default: /tmp/ratrix-audit-<timestamp>)",
    )
    p.add_argument(
        "--local-stack",
        action="store_true",
        help="Tag audit report as running against a disposable local Matrix + LiveKit stack",
    )
    p.add_argument(
        "--expect-screenshare-audio",
        action="store_true",
        help="Assert >=1 screenshare_audio_started event balanced with screenshare_audio_stopped",
    )
    p.add_argument(
        "--expect-voice-note",
        action="store_true",
        help="Assert voice-note recording/send activity occurred with zero voice-note errors",
    )
    p.add_argument(
        "--enforce-v040-budgets",
        action="store_true",
        default=False,
        help="Enforce v0.4.0 idle/voice/sharing performance budgets in the scorecard",
    )
    p.add_argument(
        "--max-idle-rss-mb",
        type=float,
        default=260.0,
        help="v0.4.0 idle peak RSS budget in MB (default: 260.0)",
    )
    p.add_argument(
        "--max-idle-private-dirty-mb",
        type=float,
        default=85.0,
        help="v0.4.0 idle peak Private_Dirty budget in MB (default: 85.0)",
    )
    p.add_argument(
        "--max-idle-threads",
        type=int,
        default=28,
        help="v0.4.0 idle peak thread-count budget (default: 28)",
    )
    p.add_argument(
        "--max-idle-cpu-pct",
        type=float,
        default=2.0,
        help="v0.4.0 idle average CPU budget in percent (default: 2.0)",
    )
    p.add_argument(
        "--max-voice-rss-mb",
        type=float,
        default=360.0,
        help="v0.4.0 in-call baseline RSS budget in MB (default: 360.0)",
    )
    p.add_argument(
        "--max-voice-proc-vram-mb",
        type=float,
        default=75.0,
        help="v0.4.0 per-PID NVIDIA VRAM budget in MB (default: 75.0)",
    )
    p.add_argument(
        "--max-sharing-rss-mb",
        type=float,
        default=620.0,
        help="v0.4.0 screenshare peak RSS budget in MB (default: 620.0)",
    )
    p.add_argument(
        "--max-sharing-private-dirty-mb",
        type=float,
        default=220.0,
        help="v0.4.0 screenshare peak Private_Dirty budget in MB (default: 220.0)",
    )
    p.add_argument(
        "--self-test",
        action="store_true",
        help="Run offline deterministic audit parser, PipeWire, RSS, and XDG-isolation self-tests",
    )
    args = p.parse_args(argv)
    if args.share_cycles < 1:
        p.error("--share-cycles must be >= 1")
    return args


def _diff_opt(end_s: Optional[float], start_s: Optional[float]) -> Optional[float]:
    if end_s is None or start_s is None:
        return None
    return round(max(0.0, end_s - start_s), 3)


def run_self_test() -> int:
    """Offline deterministic self-test for v0.3.0 audit parser, PipeWire, RSS, and XDG isolation."""
    results: List[Tuple[str, bool, str]] = []

    def check(name: str, cond: bool, detail: str) -> None:
        results.append((name, cond, detail))
        if not cond:
            print(f"[ratrix_live_audit --self-test] FAIL {name}: {detail}", file=sys.stderr)

    # 1. Redaction & ANSI stripping
    raw_secret = '\x1b[32mINFO\x1b[0m {"access_token":"s3cr3t","jwt":"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJ0ZXN0In0.sig"}'
    redacted = redact_line(strip_ansi(raw_secret))
    check(
        "redaction_and_ansi",
        "s3cr3t" not in redacted
        and "eyJhbGciOiJIUzI1NiJ9" not in redacted
        and "\x1b" not in redacted,
        "access_token, jwt, and ANSI escapes redacted",
    )

    # 2. Preserve 95 MB cold-init RSS recovery & 30 MB per-cycle RSS leak tolerances
    rec_ok, rec_delta, _ = evaluate_post_share_rss_recovery(210.0, 305.0, 95.0)
    rec_fail, _, _ = evaluate_post_share_rss_recovery(210.0, 306.0, 95.0)
    check(
        "rss_recovery_95mb_budget",
        rec_ok and rec_delta == 95.0 and not rec_fail,
        f"ok_at_95={rec_ok}, fail_at_96={not rec_fail}",
    )

    leak_ok, leak_delta, _ = evaluate_per_cycle_rss_leak(
        [{"post_share_rss_mb": 250.0}, {"post_share_rss_mb": 280.0}], 2, 30.0
    )
    leak_fail, _, _ = evaluate_per_cycle_rss_leak(
        [{"post_share_rss_mb": 250.0}, {"post_share_rss_mb": 281.0}], 2, 30.0
    )
    check(
        "per_cycle_rss_30mb_budget",
        leak_ok and leak_delta == 30.0 and not leak_fail,
        f"ok_at_30={leak_ok}, fail_at_31={not leak_fail}",
    )

    # 3. Synthetic v0.3.0 log fixture (NVENC + balanced screenshare audio + voice note + ShutdownActor)
    parsed = new_parsed_state()
    synthetic_logs = [
        (0.42, 'INFO ratrix: Initialized reconciled RTC hardware capabilities gpus=["NVIDIA GeForce RTX 4090"] runtime_backends=[Nvenc, Software] encoders=["Nvenc[H264]", "Software[H264, Vp8, Vp9]"]'),
        (0.85, "INFO ratrix_core: starting native Sliding Sync"),
        (1.35, "INFO ratrix_core: Initial Matrix sync topology ready"),
        (3.10, "INFO ratrix_rtc: LiveKit call join started"),
        (3.90, "INFO ratrix_rtc: LiveKit room connected"),
        (5.00, "INFO ratrix_media: ScreenCast portal session requested"),
        (6.20, "INFO ratrix_rtc: Publishing LiveKit screenshare video track codec=H264 fps=60 bitrate_bps=6000000 backend=Nvenc simulcast=false"),
        (6.25, 'INFO ratrix_rtc: screenshare_audio_started event="screenshare_audio_started" room_id="!lobby:localhost" sample_rate_hz=48000 channels=2'),
        (12.40, 'INFO ratrix_rtc: screenshare_audio_stopped event="screenshare_audio_stopped" room_id="!lobby:localhost" reason="user_stop"'),
        (12.45, 'INFO ratrix_rtc: StopScreenshare teardown completed room_id="!lobby:localhost" reason="user_stop"'),
        (14.10, 'INFO ratrix_core: send_voice_note filename="voice-note.wav" duration_ms=1200'),
        (14.50, 'INFO ratrix_core: session_auto_restored user_id="@alice:localhost" device_id="DEV1"'),
        (14.70, 'INFO ratrix_core: typing_notice_sent room_id="!lobby:localhost" typing=true timeout_ms=30000'),
        (14.80, 'INFO ratrix_core: unread_divider_frozen room_id="!lobby:localhost" last_read="$e1" has_remote_after_last_read=true'),
        (15.00, 'INFO ratrix_rtc: mic_profile_republished profile="StudioPure"'),
        (15.20, 'INFO ratrix_core: incoming_call_ring room_id="!dm:localhost" caller="@bob:localhost" notification_type=Ring'),
        (16.00, "INFO ratrix_core: ratrix-core actor executing ShutdownActor"),
    ]
    for ts, line in synthetic_logs:
        parse_log_line_into_state(line, redact_line(line), ts, parsed)

    # 4. Synthetic PipeWire `pw-cli ls Node` fixtures (active vs clean post-stop/post-exit)
    pw_active_fixture = """
\tid 42, type PipeWire:Interface:Node/3
\t\tnode.name = "ratrix-screenshare-audio"
\t\tapplication.name = "Ratrix"
\t\tapplication.process.id = "9999"
\tid 43, type PipeWire:Interface:Node/3
\t\tnode.name = "ratrix-voice-note-mic"
\t\tapplication.name = "Ratrix"
\t\tapplication.process.id = "9999"
\tid 44, type PipeWire:Interface:Node/3
\t\tnode.name = "alsa_output.pci-0000_00_1f.3.analog-stereo"
\t\tapplication.name = "PipeWire"
"""
    pw_clean_fixture = """
\tid 44, type PipeWire:Interface:Node/3
\t\tnode.name = "alsa_output.pci-0000_00_1f.3.analog-stereo"
\t\tapplication.name = "PipeWire"
"""
    pw_active = parse_pipewire_ratrix_nodes(pw_active_fixture, 9999)
    pw_clean = parse_pipewire_ratrix_nodes(pw_clean_fixture, None)
    check(
        "pipewire_node_detection",
        pw_active["total_nodes"] == 2
        and pw_active["screenshare_audio_nodes"] == 1
        and pw_active["voice_note_mic_nodes"] == 1
        and pw_clean["total_nodes"] == 0
        and pw_clean["screenshare_audio_nodes"] == 0
        and pw_clean["voice_note_mic_nodes"] == 0,
        f"active={pw_active}, clean={pw_clean}",
    )

    v030_pass = evaluate_v030_checks(
        parsed_snapshot=parsed,
        post_stop_pw_snapshots=[pw_clean],
        post_exit_pw_info=pw_clean,
        expect_screenshare_audio=True,
        expect_voice_note=True,
        exit_code=0,
        sent_signal=None,
    )
    pass_map = {c["name"]: c["status"] for c in v030_pass}
    expected_pass_names = (
        "encoder_capabilities_valid",
        "encoder_zero_fatal_errors",
        "screenshare_audio_balanced",
        "post_stop_pipewire_audio_clean",
        "post_exit_pw_screenshare_audio_clean",
        "post_exit_pw_voice_note_mic_clean",
        "voice_note_audit",
        "shutdown_actor_clean",
    )
    check(
        "v030_happy_path_checks",
        all(pass_map.get(n) == "PASS" for n in expected_pass_names),
        f"statuses={pass_map}",
    )

    v031_pass = evaluate_v031_checks(parsed_snapshot=parsed)
    v031_pass_map = {c["name"]: c["status"] for c in v031_pass}
    expected_v031_names = (
        "v031_typing_notice_ttl_gt_5s",
        "v031_unread_divider_remote_only",
        "v031_mic_profile_republished",
        "v031_session_auto_restored",
        "v031_incoming_call_ring",
    )
    check(
        "v031_happy_path_checks",
        all(v031_pass_map.get(n) == "PASS" for n in expected_v031_names),
        f"statuses={v031_pass_map}",
    )

    # 5. Negative fixture: software fallback, encoder fatal error, unbalanced audio, lingering PipeWire nodes, voice-note error
    bad_parsed = new_parsed_state()
    bad_logs = [
        (0.30, 'INFO ratrix: Initialized reconciled RTC hardware capabilities gpus=[] runtime_backends=[Software] encoders=["Software[H264, Vp8]"]'),
        (2.00, "ERROR ratrix_rtc: publish_screenshare_video failed: NVENC open failed"),
        (2.10, 'INFO ratrix_rtc: screenshare_audio_started event="screenshare_audio_started" room_id="!lobby:localhost"'),
        (2.40, 'INFO ratrix_core: typing_notice_sent room_id="!lobby:localhost" typing=true timeout_ms=5000'),
        (2.60, 'INFO ratrix_core: unread_divider_frozen room_id="!lobby:localhost" last_read="$own" has_remote_after_last_read=false'),
        (3.00, "WARN ratrix_media: PipeWire voice-note stream entered Error state"),
    ]
    for ts, line in bad_logs:
        parse_log_line_into_state(line, redact_line(line), ts, bad_parsed)

    v030_fail = evaluate_v030_checks(
        parsed_snapshot=bad_parsed,
        post_stop_pw_snapshots=[pw_active],
        post_exit_pw_info=pw_active,
        expect_screenshare_audio=True,
        expect_voice_note=True,
        exit_code=0,
        sent_signal=None,
    )
    fail_map = {c["name"]: c["status"] for c in v030_fail}
    check(
        "v030_negative_detections",
        fail_map.get("encoder_capabilities_valid") == "PASS"  # Software fallback is valid
        and fail_map.get("encoder_zero_fatal_errors") == "FAIL"
        and fail_map.get("screenshare_audio_balanced") == "FAIL"
        and fail_map.get("post_stop_pipewire_audio_clean") == "FAIL"
        and fail_map.get("post_exit_pw_screenshare_audio_clean") == "FAIL"
        and fail_map.get("post_exit_pw_voice_note_mic_clean") == "FAIL"
        and fail_map.get("voice_note_audit") == "FAIL"
        and fail_map.get("shutdown_actor_clean") == "FAIL",
        f"statuses={fail_map}",
    )

    v031_fail = evaluate_v031_checks(parsed_snapshot=bad_parsed)
    v031_fail_map = {c["name"]: c["status"] for c in v031_fail}
    check(
        "v031_negative_detections",
        v031_fail_map.get("v031_typing_notice_ttl_gt_5s") == "FAIL"
        and v031_fail_map.get("v031_unread_divider_remote_only") == "FAIL",
        f"statuses={v031_fail_map}",
    )

    # 5b. RTC/E2EE key-exchange & ratrix_rtc/ratrix_media ERROR log checks
    rtc_clean_map = {c["name"]: c["status"] for c in evaluate_rtc_log_checks(parsed_snapshot=parsed)}
    check(
        "rtc_log_checks_happy_path",
        rtc_clean_map.get("rtc_no_malformed_encryption_keys") == "PASS"
        and rtc_clean_map.get("rtc_no_rejected_encryption_keys") == "PASS"
        and rtc_clean_map.get("rtc_media_zero_error_lines") == "PASS",
        f"statuses={rtc_clean_map}",
    )

    rtc_bad_parsed = new_parsed_state()
    rtc_bad_logs = [
        (1.00, "WARN ratrix_rtc::matrix_signalling: Malformed RTC encryption_keys payload sender=@bob:localhost"),
        (1.10, "WARN ratrix_rtc::matrix_signalling: Rejected RTC encryption_keys to-device event sender=@bob:localhost"),
        (1.20, "ERROR ratrix_media::linux::pipewire_capture: PipeWire stream failed"),
    ]
    for ts, line in rtc_bad_logs:
        parse_log_line_into_state(line, redact_line(line), ts, rtc_bad_parsed)
    rtc_fail_map = {
        c["name"]: c["status"] for c in evaluate_rtc_log_checks(parsed_snapshot=rtc_bad_parsed)
    }
    check(
        "rtc_log_checks_negative_detections",
        rtc_fail_map.get("rtc_no_malformed_encryption_keys") == "FAIL"
        and rtc_fail_map.get("rtc_no_rejected_encryption_keys") == "FAIL"
        and rtc_fail_map.get("rtc_media_zero_error_lines") == "FAIL",
        f"statuses={rtc_fail_map}",
    )

    # 6. smaps PipeWire memfd diff check
    snap_a = parse_smaps_text(
        "7f000000-7f010000 rw-s 00000000 00:01 123 /memfd:pipewire-mempool (deleted)\n"
        "Size:               1024 kB\n"
        "Rss:                 512 kB\n"
    )
    snap_b = parse_smaps_text(
        "7f000000-7f020000 rw-s 00000000 00:01 123 /memfd:pipewire-mempool (deleted)\n"
        "Size:               2048 kB\n"
        "Rss:                1536 kB\n"
    )
    sdiff = diff_smaps(snap_a, snap_b)
    check(
        "smaps_pipewire_memfd_diff",
        sdiff["pipewire_memfd_delta_mb"] == 1.0,
        f"pipewire_memfd_delta_mb={sdiff['pipewire_memfd_delta_mb']}",
    )

    # 7. --xdg-root isolation helper & user-profile protection guardrail
    tmp_xdg = Path(tempfile.mkdtemp(prefix="ratrix-audit-selftest-xdg-", dir="/tmp"))
    try:
        iso_env = build_isolated_xdg_env(tmp_xdg, base_env={})
        xdg_ok = (
            iso_env["XDG_CONFIG_HOME"] == str((tmp_xdg / "config").resolve())
            and iso_env["XDG_DATA_HOME"] == str((tmp_xdg / "data").resolve())
            and iso_env["XDG_CACHE_HOME"] == str((tmp_xdg / "cache").resolve())
            and iso_env["XDG_STATE_HOME"] == str((tmp_xdg / "state").resolve())
            and Path(iso_env["XDG_STATE_HOME"]).is_dir()
            and iso_env["RATRIX_STORE_DIR"] == str((tmp_xdg / "data" / "ratrix" / "session").resolve())
            and Path(iso_env["RATRIX_STORE_DIR"]).is_dir()
        )
        check("xdg_root_isolation", xdg_ok, f"xdg_root={tmp_xdg}")

        blocked_real_profile = False
        try:
            build_isolated_xdg_env(Path.home() / ".local" / "share" / "ratrix", base_env={}, create_dirs=False)
        except ValueError:
            blocked_real_profile = True
        check(
            "xdg_guardrail_blocks_real_profile",
            blocked_real_profile,
            "blocked ~/.local/share/ratrix",
        )

        blocked_real_state = False
        try:
            build_isolated_xdg_env(Path.home() / ".local" / "state" / "ratrix", base_env={}, create_dirs=False)
        except ValueError:
            blocked_real_state = True
        check(
            "xdg_guardrail_blocks_real_state",
            blocked_real_state,
            "blocked ~/.local/state/ratrix",
        )
    finally:
        shutil.rmtree(tmp_xdg, ignore_errors=True)

    # 8. P08 deferred startup hardware-capability log line & --require-nvenc compatibility
    deferred_parsed = new_parsed_state()
    deferred_line = (
        "INFO ratrix: Initialized host hardware capabilities "
        "(libwebrtc runtime encoder probe deferred) "
        'gpus=["NVIDIA GeForce RTX 4090"] '
        'encoders=["Nvenc[H264]", "Software[H264, Vp8, Vp9]"]'
    )
    parse_log_line_into_state(
        deferred_line, redact_line(deferred_line), 0.25, deferred_parsed
    )
    check(
        "p08_deferred_hw_caps_log_parsing",
        deferred_parsed["t_hw_caps_s"] == 0.25
        and any("RTX 4090" in g for g in deferred_parsed["gpus"])
        and any("Nvenc[H264]" in e for e in deferred_parsed["encoders"])
        and deferred_parsed["hw_probe_deferred"] is True
        and deferred_parsed["runtime_backends"] == []
        and nvenc_runtime_backend_satisfied(deferred_parsed),
        (
            f"t={deferred_parsed['t_hw_caps_s']}, gpus={deferred_parsed['gpus']}, "
            f"encoders={deferred_parsed['encoders']}, "
            f"deferred={deferred_parsed['hw_probe_deferred']}, "
            f"backends={deferred_parsed['runtime_backends']}"
        ),
    )
    reconciled_line = (
        "INFO ratrix: Initialized reconciled RTC hardware capabilities "
        'gpus=["NVIDIA GeForce RTX 4090"] runtime_backends=[Nvenc, Software] '
        'encoders=["Nvenc[H264]", "Software[H264, Vp8, Vp9]"]'
    )
    parse_log_line_into_state(
        reconciled_line, redact_line(reconciled_line), 0.50, deferred_parsed
    )
    no_deferred_parsed = new_parsed_state()
    no_deferred_parsed["encoders"] = ["Nvenc[H264]"]
    check(
        "p08_deferred_nvenc_require_compat",
        any("Nvenc" in b for b in deferred_parsed["runtime_backends"])
        and deferred_parsed["hw_probe_deferred"] is True
        and nvenc_runtime_backend_satisfied(deferred_parsed)
        and not nvenc_runtime_backend_satisfied(no_deferred_parsed),
        f"runtime_backends={deferred_parsed['runtime_backends']}",
    )

    # 9. /proc/<pid>/smaps_rollup parsing
    rollup_pss_mb, rollup_private_dirty_mb = parse_smaps_rollup_text(
        "55d0c0000000-7ffc00000000 ---p 00000000 00:00 0\n"
        "Rss:               10240 kB\n"
        "Pss:                2048 kB\n"
        "Pss_Dirty:          1500 kB\n"
        "Private_Dirty:       512 kB\n"
    )
    check(
        "smaps_rollup_pss_private_dirty_parsing",
        rollup_pss_mb == 2.0 and rollup_private_dirty_mb == 0.5,
        f"pss_mb={rollup_pss_mb}, private_dirty_mb={rollup_private_dirty_mb}",
    )

    # 10. nvidia-smi --query-compute-apps per-PID VRAM parsing
    proc_vram_mb = parse_nvidia_proc_vram_csv("1111, 2048\n4242, 51\n", 4242)
    missing_vram_mb = parse_nvidia_proc_vram_csv("1111, 2048\n", 4242)
    check(
        "nvidia_proc_vram_csv_parsing",
        proc_vram_mb == 51.0 and missing_vram_mb is None,
        f"proc_vram_mb={proc_vram_mb}, missing={missing_vram_mb}",
    )

    # 11. v0.4.0 performance budget enforcement
    idle_pass_map = {
        c["name"]: c["status"]
        for c in evaluate_v040_budget_checks(
            mode="idle",
            summary={
                "peak_rss_mb": 240.0,
                "peak_private_dirty_mb": 80.0,
                "peak_threads": 24,
                "avg_cpu_pct": 9.9,
                "idle_steady_avg_cpu_pct": 1.0,
                "peak_proc_vram_mb": 50.0,
            },
        )
    }
    idle_fail_map = {
        c["name"]: c["status"]
        for c in evaluate_v040_budget_checks(
            mode="idle",
            summary={
                "peak_rss_mb": 261.0,
                "peak_private_dirty_mb": 86.0,
                "peak_threads": 29,
                "avg_cpu_pct": 0.5,
                "idle_steady_avg_cpu_pct": 2.1,
                "peak_proc_vram_mb": 76.0,
            },
        )
    }
    interactive_pass_map = {
        c["name"]: c["status"]
        for c in evaluate_v040_budget_checks(
            mode="interactive",
            summary={
                "in_call_baseline_rss_mb": 340.0,
                "in_call_baseline_proc_vram_mb": 70.0,
                "sharing_peak_rss_mb": 600.0,
                "sharing_peak_private_dirty_mb": 200.0,
            },
        )
    }
    interactive_fail_map = {
        c["name"]: c["status"]
        for c in evaluate_v040_budget_checks(
            mode="interactive",
            summary={
                "in_call_baseline_rss_mb": 361.0,
                "in_call_baseline_proc_vram_mb": 76.0,
                "sharing_peak_rss_mb": 621.0,
                "sharing_peak_private_dirty_mb": 221.0,
            },
        )
    }
    check(
        "v040_budget_checks_happy_and_fail",
        bool(idle_pass_map)
        and all(status == "PASS" for status in idle_pass_map.values())
        and bool(idle_fail_map)
        and all(status == "FAIL" for status in idle_fail_map.values())
        and bool(interactive_pass_map)
        and all(status == "PASS" for status in interactive_pass_map.values())
        and bool(interactive_fail_map)
        and all(status == "FAIL" for status in interactive_fail_map.values()),
        (
            f"idle_pass={idle_pass_map}, idle_fail={idle_fail_map}, "
            f"interactive_pass={interactive_pass_map}, "
            f"interactive_fail={interactive_fail_map}"
        ),
    )

    check(
        "v040_sharing_private_dirty_budget_check",
        interactive_pass_map.get(
            "v040_interactive_sharing_peak_private_dirty_within_budget"
        )
        == "PASS"
        and interactive_fail_map.get(
            "v040_interactive_sharing_peak_private_dirty_within_budget"
        )
        == "FAIL",
        f"pass={interactive_pass_map.get('v040_interactive_sharing_peak_private_dirty_within_budget')}, "
        f"fail={interactive_fail_map.get('v040_interactive_sharing_peak_private_dirty_within_budget')}",
    )

    deferred_tol_snapshot = {"hw_probe_deferred": True}
    non_deferred_tol_snapshot = {"hw_probe_deferred": False}
    deferred_tol = resolve_post_share_rss_tolerance_mb(None, deferred_tol_snapshot)
    non_deferred_tol = resolve_post_share_rss_tolerance_mb(None, non_deferred_tol_snapshot)
    override_tol = resolve_post_share_rss_tolerance_mb(123.0, deferred_tol_snapshot)
    check(
        "post_share_rss_tolerance_deferred_cuda_defaults",
        deferred_tol == 210.0
        and non_deferred_tol == 95.0
        and override_tol == 123.0
        and resolve_post_share_rss_tolerance_mb(None, {}) == 95.0,
        (
            f"deferred={deferred_tol}, non_deferred={non_deferred_tol}, "
            f"override={override_tol}"
        ),
    )

    # 12. False-positive fixes: deferred hw probe, steady-state idle CPU, post-exit baseline PW
    deferred_check_parsed = new_parsed_state()
    deferred_check_parsed["t_hw_caps_s"] = 0.25
    deferred_check_parsed["hw_probe_deferred"] = True
    deferred_check_parsed["runtime_backends"] = []
    deferred_check_parsed["encoders"] = ["Nvenc[H264]", "Software[H264, Vp8, Vp9]"]
    deferred_check_map = {
        c["name"]: c["status"]
        for c in evaluate_v030_checks(
            parsed_snapshot=deferred_check_parsed,
            post_stop_pw_snapshots=[],
            post_exit_pw_info=None,
            expect_screenshare_audio=False,
            expect_voice_note=False,
            exit_code=0,
            sent_signal=None,
        )
    }
    no_prefix_parsed = dict(deferred_check_parsed)
    no_prefix_parsed["encoders"] = ["Unknown[H264]"]
    no_prefix_map = {
        c["name"]: c["status"]
        for c in evaluate_v030_checks(
            parsed_snapshot=no_prefix_parsed,
            post_stop_pw_snapshots=[],
            post_exit_pw_info=None,
            expect_screenshare_audio=False,
            expect_voice_note=False,
            exit_code=0,
            sent_signal=None,
        )
    }
    check(
        "deferred_hw_probe_encoder_capabilities",
        deferred_check_map.get("encoder_capabilities_valid") == "PASS"
        and no_prefix_map.get("encoder_capabilities_valid") == "FAIL",
        f"deferred={deferred_check_map.get('encoder_capabilities_valid')}, "
        f"no_prefix={no_prefix_map.get('encoder_capabilities_valid')}",
    )

    steady_samples = [
        {"phase": "idle", "elapsed_s": 0.0, "cpu_pct": 50.0},
        {"phase": "idle", "elapsed_s": 0.5, "cpu_pct": 40.0},
        {"phase": "idle", "elapsed_s": 1.0, "cpu_pct": 30.0},
        {"phase": "idle", "elapsed_s": 2.0, "cpu_pct": 1.0},
        {"phase": "idle", "elapsed_s": 2.5, "cpu_pct": 1.0},
    ]
    short_idle_samples = [
        {"phase": "idle", "elapsed_s": 0.0, "cpu_pct": 20.0},
        {"phase": "idle", "elapsed_s": 0.5, "cpu_pct": 20.0},
        {"phase": "idle", "elapsed_s": 1.0, "cpu_pct": 2.0},
        {"phase": "idle", "elapsed_s": 1.5, "cpu_pct": 2.0},
    ]
    steady_avg = compute_idle_steady_avg_cpu_pct(steady_samples)
    short_avg = compute_idle_steady_avg_cpu_pct(short_idle_samples)
    check(
        "idle_steady_avg_cpu",
        steady_avg == 1.0 and short_avg == 2.0,
        f"steady_avg={steady_avg}, short_avg={short_avg}",
    )

    check(
        "post_exit_pipewire_clean_baseline",
        post_exit_pipewire_clean_passed(0, 2)
        and post_exit_pipewire_clean_passed(2, 2)
        and post_exit_pipewire_clean_passed(1, 2)
        and not post_exit_pipewire_clean_passed(3, 2)
        and not post_exit_pipewire_clean_passed(1, None)
        and not post_exit_pipewire_clean_passed(1, 0),
        "baseline-tolerant post_exit_pipewire_clean",
    )

    passed = sum(1 for _, ok, _ in results if ok)
    total = len(results)
    print(f"[ratrix_live_audit --self-test] {passed}/{total} checks passed")
    return 0 if passed == total else 1


def main(argv: Optional[List[str]] = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()

    mode = args.mode
    if args.interactive_call_secs > 0:
        print(
            "[audit] Notice: --interactive-call-secs is deprecated; activating --mode interactive.",
            flush=True,
        )
        mode = "interactive"

    check_post_share_rss = bool(args.check_post_share_rss or args.share_cycles >= 2)

    if args.build:
        env = os.environ.copy()
        print("[audit] Building release binary: cargo build --release -p ratrix --locked")
        build_res = subprocess.run(
            ["cargo", "build", "--release", "-p", "ratrix", "--locked"],
            env=env,
            check=False,
        )
        if build_res.returncode != 0:
            print("[audit] FAIL: cargo build --release failed", file=sys.stderr)
            return 1

    bin_path = Path(args.binary)
    if not bin_path.exists():
        print(f"[audit] FAIL: binary not found at {bin_path}", file=sys.stderr)
        return 1

    ts_label = dt.datetime.now().strftime("%Y%m%d-%H%M%S")
    out_dir = Path(args.out_dir) if args.out_dir else Path(f"/tmp/ratrix-audit-{ts_label}")
    out_dir.mkdir(parents=True, exist_ok=True)
    log_path = out_dir / "ratrix.log"
    csv_path = out_dir / "metrics.csv"
    report_path = out_dir / "report.json"

    _, _, _, baseline_vram_mb = sample_nvidia_smi()
    baseline_pw_info = inspect_pipewire_ratrix_nodes(None)
    baseline_pw_nodes = (
        int(baseline_pw_info["total_nodes"]) if baseline_pw_info is not None else None
    )

    if args.xdg_root:
        env = build_isolated_xdg_env(Path(args.xdg_root), base_env=os.environ.copy())
        print(f"[audit] Isolated XDG sandbox active at {Path(args.xdg_root).resolve()}", flush=True)
    else:
        env = os.environ.copy()
    env["RUST_LOG"] = "info"

    start_mono = time.monotonic()
    proc = subprocess.Popen(
        [str(bin_path)],
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        bufsize=1,
        env=env,
    )

    state_lock = threading.Lock()
    reader_failed = threading.Event()
    reader_error: Optional[str] = None
    phase_timestamps: Dict[str, Optional[float]] = {name: None for name in INTERACTIVE_STATES}
    if mode == "interactive":
        phase_timestamps["BOOTING"] = 0.0

    parsed: Dict[str, Any] = new_parsed_state()
    log_lines: List[str] = []
    post_stop_pw_snapshots: List[Dict[str, Any]] = []
    initial_smaps: Optional[Dict[str, Dict[str, int]]] = None
    final_smaps: Optional[Dict[str, Dict[str, int]]] = None

    current_state = "BOOTING" if mode == "interactive" else "idle"
    completed_share_cycles = 0
    cycle_publish_cursor = 0
    cycle_stop_cursor = 0
    cycle_share_start_s: Optional[float] = None
    cycle_post_share_start_s: Optional[float] = None
    cycle_records: List[Dict[str, Any]] = []

    def print_state_transition(state: str, elapsed_s: float, message: str) -> None:
        print(f"[audit {elapsed_s:5.1f}s] STATE: {state} \u2014 {message}", flush=True)

    def transition_state_locked(
        new_state: str,
        elapsed_s: float,
        message: str,
        allow_backward: bool = False,
    ) -> None:
        nonlocal current_state
        if mode != "interactive":
            return
        if new_state == current_state:
            return
        if new_state != "TEARDOWN" and not allow_backward:
            cur_idx = STATE_INDEX.get(current_state, -1)
            new_idx = STATE_INDEX.get(new_state, -1)
            if new_idx <= cur_idx:
                return
        current_state = new_state
        if phase_timestamps.get(new_state) is None:
            phase_timestamps[new_state] = round(elapsed_s, 3)
        print_state_transition(new_state, elapsed_s, message)

    if mode == "interactive":
        print_state_transition("BOOTING", 0.0, "Launching Ratrix (RUST_LOG=info)...")

    def reader_loop() -> None:
        nonlocal cycle_publish_cursor, cycle_stop_cursor, cycle_share_start_s, cycle_post_share_start_s, reader_error
        try:
            assert proc.stdout is not None
            for raw in proc.stdout:
                elapsed = time.monotonic() - start_mono
                clean = strip_ansi(raw.rstrip("\r\n"))
                redacted = redact_line(clean)
                with state_lock:
                    log_lines.append(f"[{elapsed:8.3f}s] {redacted}")
                    signals = parse_log_line_into_state(clean, redacted, elapsed, parsed)

                    if signals.get("sync_started"):
                        transition_state_locked(
                            "SYNCING",
                            elapsed,
                            "Matrix sync started...",
                        )

                    if signals.get("sync_ready"):
                        transition_state_locked(
                            "READY_WAIT_CALL",
                            elapsed,
                            "Sync done. Join a voice channel in Ratrix...",
                        )

                    if signals.get("call_join_started"):
                        transition_state_locked(
                            "CONNECTING_CALL",
                            elapsed,
                            "Joining LiveKit voice call...",
                        )

                    if signals.get("call_connected"):
                        transition_state_locked(
                            "IN_CALL_WAIT_SHARE",
                            elapsed,
                            "Call connected. Start screenshare in Ratrix...",
                        )

                    if signals.get("portal_requested"):
                        transition_state_locked(
                            "PORTAL_PICKING",
                            elapsed,
                            "Choose your monitor/window in KDE...",
                        )

                    if "screenshare_published" in signals:
                        entry = signals["screenshare_published"]
                        if (
                            len(parsed["screenshare_publishes"]) > cycle_publish_cursor
                            and current_state in ("IN_CALL_WAIT_SHARE", "PORTAL_PICKING")
                        ):
                            cycle_publish_cursor = len(parsed["screenshare_publishes"])
                            cycle_share_start_s = elapsed
                            backend = entry.get("backend") or "unknown"
                            codec = entry.get("codec") or "unknown"
                            cycle_prefix = (
                                f"[Cycle {completed_share_cycles + 1}/{args.share_cycles}] "
                                if args.share_cycles >= 2
                                else ""
                            )
                            transition_state_locked(
                                "SHARING_SAMPLING",
                                elapsed,
                                f"{cycle_prefix}{backend} {codec} active, sampling for {args.share_sample_secs:.1f}s...",
                            )

                    if signals.get("screenshare_stopped"):
                        if (
                            check_post_share_rss
                            and len(parsed["screenshare_stop_lines"]) > cycle_stop_cursor
                            and current_state in ("SHARING_SAMPLING", "WAIT_STOP_SHARE")
                        ):
                            cycle_stop_cursor = len(parsed["screenshare_stop_lines"])
                            cycle_post_share_start_s = elapsed
                            cycle_prefix = (
                                f"[Cycle {completed_share_cycles + 1}/{args.share_cycles}] "
                                if args.share_cycles >= 2
                                else ""
                            )
                            transition_state_locked(
                                "POST_SHARE_SAMPLING",
                                elapsed,
                                f"{cycle_prefix}Screenshare stopped; sampling post-stop RSS for 3.0s...",
                            )
        except Exception as exc:
            err_msg = f"{type(exc).__name__}: {exc}"
            tb_str = traceback.format_exc().strip()
            elapsed_err = time.monotonic() - start_mono
            with state_lock:
                reader_error = err_msg
                log_lines.append(f"[{elapsed_err:8.3f}s] [audit reader_loop error] {tb_str}")
            print(f"[audit] ERROR in reader_loop: {err_msg}", file=sys.stderr, flush=True)
            reader_failed.set()

    reader = threading.Thread(target=reader_loop, daemon=True)
    reader.start()

    samples: List[Dict[str, Any]] = []
    prev_ticks: Optional[int] = None
    prev_wall: Optional[float] = None

    def collect_sample(phase: str) -> None:
        nonlocal prev_ticks, prev_wall, initial_smaps
        now = time.monotonic()
        elapsed = now - start_mono
        if initial_smaps is None and proc.poll() is None:
            initial_smaps = snapshot_smaps(proc.pid)
        ticks = read_proc_cpu_ticks(proc.pid)
        cpu_pct: Optional[float] = None
        if ticks is not None and prev_ticks is not None and prev_wall is not None:
            dt_wall = now - prev_wall
            if dt_wall > 0:
                cpu_pct = round(((ticks - prev_ticks) / CLK_TCK) / dt_wall * 100.0, 2)
        prev_ticks = ticks
        prev_wall = now

        rss_mb = read_proc_rss_mb(proc.pid)
        threads = read_proc_threads(proc.pid)
        open_fds = read_proc_fds(proc.pid)
        pw_nodes = count_pipewire_ratrix_nodes(proc.pid)
        gpu_util, gpu_enc, gpu_dec, gpu_vram = sample_nvidia_smi()
        pss_mb, private_dirty_mb = read_proc_smaps_rollup_mb(proc.pid)
        proc_vram_mb = sample_nvidia_proc_vram_mb(proc.pid)

        samples.append(
            {
                "elapsed_s": round(elapsed, 3),
                "phase": phase,
                "cpu_pct": cpu_pct,
                "rss_mb": round(rss_mb, 2) if rss_mb is not None else None,
                "threads": threads,
                "open_fds": open_fds,
                "pw_ratrix_nodes": pw_nodes,
                "gpu_util_pct": gpu_util,
                "gpu_enc_pct": gpu_enc,
                "gpu_dec_pct": gpu_dec,
                "gpu_vram_mb": gpu_vram,
                "pss_mb": pss_mb,
                "private_dirty_mb": private_dirty_mb,
                "proc_vram_mb": (
                    round(proc_vram_mb, 2) if proc_vram_mb is not None else None
                ),
            }
        )

    interrupted = False
    ceiling_hit = False

    try:
        if mode == "idle":
            end_at = time.monotonic() + max(0.0, args.idle_secs)
            while time.monotonic() < end_at:
                if proc.poll() is not None or reader_failed.is_set():
                    break
                collect_sample("idle")
                if reader_failed.wait(timeout=0.5):
                    break
        else:
            max_wait_end = start_mono + max(1.0, args.max_wait_secs)
            share_sample_end: Optional[float] = None
            post_share_sample_end: Optional[float] = None
            cycle_sample_start_idx = 0
            while proc.poll() is None and not reader_failed.is_set():
                now = time.monotonic()
                with state_lock:
                    phase = current_state
                    t_share_start = cycle_share_start_s
                    t_post_share_start = cycle_post_share_start_s

                if phase == "SHARING_SAMPLING":
                    if share_sample_end is None and t_share_start is not None:
                        share_sample_end = start_mono + t_share_start + max(0.0, args.share_sample_secs)
                    if share_sample_end is not None and now >= share_sample_end:
                        if check_post_share_rss:
                            with state_lock:
                                cycle_prefix = (
                                    f"[Cycle {completed_share_cycles + 1}/{args.share_cycles}] "
                                    if args.share_cycles >= 2
                                    else ""
                                )
                                transition_state_locked(
                                    "WAIT_STOP_SHARE",
                                    now - start_mono,
                                    f"{cycle_prefix}Active screenshare sampled. Click Stop Screenshare in Ratrix (staying in voice call)...",
                                )
                                phase = current_state
                        else:
                            break
                elif phase == "POST_SHARE_SAMPLING":
                    if post_share_sample_end is None and t_post_share_start is not None:
                        post_share_sample_end = start_mono + t_post_share_start + 3.0
                    if post_share_sample_end is not None and now >= post_share_sample_end:
                        cycle_samples = samples[cycle_sample_start_idx:]
                        share_rss_vals = [
                            s["rss_mb"]
                            for s in cycle_samples
                            if s["phase"] == "SHARING_SAMPLING" and s["rss_mb"] is not None
                        ]
                        post_rss_vals = [
                            s["rss_mb"]
                            for s in cycle_samples
                            if s["phase"] == "POST_SHARE_SAMPLING" and s["rss_mb"] is not None
                        ]
                        cycle_smaps = snapshot_smaps(proc.pid)
                        cycle_fds = snapshot_fds(proc.pid)
                        pw_post_stop = inspect_pipewire_ratrix_nodes(proc.pid)
                        if pw_post_stop is not None:
                            post_stop_pw_snapshots.append(pw_post_stop)
                        with state_lock:
                            completed_share_cycles += 1
                            cycle_num = completed_share_cycles
                            cycle_records.append(
                                {
                                    "cycle": cycle_num,
                                    "post_share_rss_mb": (
                                        round(statistics.mean(post_rss_vals), 2)
                                        if post_rss_vals
                                        else None
                                    ),
                                    "sharing_peak_rss_mb": (
                                        round(max(share_rss_vals), 2)
                                        if share_rss_vals
                                        else None
                                    ),
                                    "smaps": cycle_smaps,
                                    "fds": cycle_fds,
                                }
                            )
                            if completed_share_cycles < args.share_cycles:
                                next_cycle = completed_share_cycles + 1
                                share_sample_end = None
                                post_share_sample_end = None
                                cycle_sample_start_idx = len(samples)
                                cycle_share_start_s = None
                                cycle_post_share_start_s = None
                                cycle_publish_cursor = len(parsed["screenshare_publishes"])
                                cycle_stop_cursor = len(parsed["screenshare_stop_lines"])
                                transition_state_locked(
                                    "IN_CALL_WAIT_SHARE",
                                    now - start_mono,
                                    f"Cycle {next_cycle}/{args.share_cycles} — Start screenshare again in Ratrix (staying in the same call)...",
                                    allow_backward=True,
                                )
                                phase = current_state
                            else:
                                break
                elif now >= max_wait_end:
                    ceiling_hit = True
                    break

                collect_sample(phase)
                if reader_failed.wait(timeout=0.5):
                    break
    except KeyboardInterrupt:
        interrupted = True

    teardown_elapsed = time.monotonic() - start_mono
    if mode == "interactive":
        with state_lock:
            if interrupted:
                teardown_msg = "Interrupted (Ctrl+C); shutting down Ratrix..."
            elif reader_error is not None:
                teardown_msg = f"Audit reader error ({reader_error}); shutting down Ratrix..."
            elif ceiling_hit:
                teardown_msg = f"Safety ceiling ({args.max_wait_secs:.0f}s) reached; shutting down..."
            elif proc.poll() is not None:
                teardown_msg = "Ratrix process exited; finalizing audit..."
            else:
                teardown_msg = "Sampling complete; sending SIGINT for graceful exit..."
            transition_state_locked("TEARDOWN", teardown_elapsed, teardown_msg)

    if proc.poll() is None:
        final_smaps = snapshot_smaps(proc.pid)

    # Clean teardown: SIGINT -> wait 5s -> SIGTERM fallback
    sent_signal: Optional[int] = None
    forced_kill = False
    if proc.poll() is None:
        sent_signal = signal.SIGINT
        proc.send_signal(signal.SIGINT)
        try:
            proc.wait(timeout=5.0)
        except subprocess.TimeoutExpired:
            sent_signal = signal.SIGTERM
            proc.terminate()
            try:
                proc.wait(timeout=5.0)
            except subprocess.TimeoutExpired:
                forced_kill = True
                proc.kill()
                proc.wait(timeout=2.0)

    exit_code = proc.returncode
    reader.join(timeout=2.0)

    time.sleep(0.5)
    post_exit_pw_info = inspect_pipewire_ratrix_nodes(None)
    post_exit_pw_nodes = (
        int(post_exit_pw_info["total_nodes"]) if post_exit_pw_info is not None else None
    )
    _, _, _, post_exit_vram_mb = sample_nvidia_smi()
    vram_delta_mb: Optional[float] = None
    if baseline_vram_mb is not None and post_exit_vram_mb is not None:
        vram_delta_mb = round(post_exit_vram_mb - baseline_vram_mb, 2)

    with state_lock:
        log_path.write_text("\n".join(log_lines) + ("\n" if log_lines else ""), encoding="utf-8")
        parsed_snapshot = copy.deepcopy(parsed)
        phase_ts_snapshot = dict(phase_timestamps)
        reader_error_snapshot = reader_error

    csv_fields = [
        "elapsed_s",
        "phase",
        "cpu_pct",
        "rss_mb",
        "threads",
        "open_fds",
        "pw_ratrix_nodes",
        "gpu_util_pct",
        "gpu_enc_pct",
        "gpu_dec_pct",
        "gpu_vram_mb",
        "pss_mb",
        "private_dirty_mb",
        "proc_vram_mb",
    ]
    with csv_path.open("w", newline="", encoding="utf-8") as fh:
        writer = csv.DictWriter(fh, fieldnames=csv_fields)
        writer.writeheader()
        writer.writerows(samples)

    def max_metric(key: str, phase_filter: Optional[str] = None) -> Optional[float]:
        vals = [
            s[key]
            for s in samples
            if s[key] is not None and (phase_filter is None or s["phase"] == phase_filter)
        ]
        return round(max(vals), 2) if vals else None

    def mean_metric(key: str, phase_filter: Optional[str] = None) -> Optional[float]:
        vals = [
            s[key]
            for s in samples
            if s[key] is not None and (phase_filter is None or s["phase"] == phase_filter)
        ]
        return round(statistics.mean(vals), 2) if vals else None

    boot_to_hw_s = parsed_snapshot["t_hw_caps_s"]
    sync_duration_s = _diff_opt(
        phase_ts_snapshot.get("READY_WAIT_CALL"),
        phase_ts_snapshot.get("SYNCING"),
    )
    if sync_duration_s is None:
        sync_duration_s = _diff_opt(
            parsed_snapshot["t_first_sync_response_s"],
            parsed_snapshot["t_sliding_sync_start_s"],
        )
    call_connect_duration_s = _diff_opt(
        phase_ts_snapshot.get("IN_CALL_WAIT_SHARE"),
        phase_ts_snapshot.get("CONNECTING_CALL"),
    )
    portal_pick_duration_s = _diff_opt(
        phase_ts_snapshot.get("SHARING_SAMPLING"),
        phase_ts_snapshot.get("PORTAL_PICKING"),
    )
    sharing_sample_duration_s = _diff_opt(
        phase_ts_snapshot.get("WAIT_STOP_SHARE") or phase_ts_snapshot.get("TEARDOWN"),
        phase_ts_snapshot.get("SHARING_SAMPLING"),
    )
    post_share_sample_duration_s = _diff_opt(
        phase_ts_snapshot.get("TEARDOWN"),
        phase_ts_snapshot.get("POST_SHARE_SAMPLING"),
    )

    first_share_s = phase_ts_snapshot.get("SHARING_SAMPLING")
    baseline_vals = [
        s["rss_mb"]
        for s in samples
        if s["phase"] == "IN_CALL_WAIT_SHARE"
        and s["rss_mb"] is not None
        and (first_share_s is None or s["elapsed_s"] < first_share_s)
    ]
    in_call_baseline_rss_mb = round(statistics.mean(baseline_vals), 2) if baseline_vals else None
    if in_call_baseline_rss_mb is None:
        in_call_baseline_rss_mb = mean_metric("rss_mb", phase_filter="CONNECTING_CALL")
    sharing_peak_rss_mb = max_metric("rss_mb", phase_filter="SHARING_SAMPLING")
    sharing_peak_private_dirty_mb = max_metric(
        "private_dirty_mb", phase_filter="SHARING_SAMPLING"
    )

    def phase_baseline_metric(key: str) -> Optional[float]:
        vals = [
            s[key]
            for s in samples
            if s["phase"] == "IN_CALL_WAIT_SHARE"
            and s[key] is not None
            and (first_share_s is None or s["elapsed_s"] < first_share_s)
        ]
        if vals:
            return round(statistics.mean(vals), 2)
        return mean_metric(key, phase_filter="CONNECTING_CALL")

    in_call_baseline_private_dirty_mb = phase_baseline_metric("private_dirty_mb")
    in_call_baseline_proc_vram_mb = phase_baseline_metric("proc_vram_mb")
    peak_proc_vram_mb = max_metric("proc_vram_mb")
    post_share_rss_mb = (
        cycle_records[-1]["post_share_rss_mb"]
        if cycle_records and cycle_records[-1]["post_share_rss_mb"] is not None
        else mean_metric("rss_mb", phase_filter="POST_SHARE_SAMPLING")
    )
    stop_1_rss_mb: Optional[float] = (
        cycle_records[0]["post_share_rss_mb"]
        if cycle_records and cycle_records[0]["post_share_rss_mb"] is not None
        else (
            post_share_rss_mb
            if check_post_share_rss and not cycle_records
            else None
        )
    )
    cold_init_rss_delta_mb: Optional[float] = (
        round(stop_1_rss_mb - in_call_baseline_rss_mb, 2)
        if in_call_baseline_rss_mb is not None and stop_1_rss_mb is not None
        else None
    )

    per_cycle_rss_delta_mb: Optional[float] = None
    per_cycle_fd_delta: Optional[float] = None
    pipewire_memfd_delta_mb: Optional[float] = None
    smaps_diff: Optional[Dict[str, Any]] = None
    fds_diff: Optional[Dict[str, Any]] = None
    leak_diff_path: Optional[Path] = None

    if mode == "interactive" and args.share_cycles >= 2 and len(cycle_records) >= 2:
        c1 = cycle_records[0]
        c_last = cycle_records[-1]
        denom = len(cycle_records) - 1
        if c1["post_share_rss_mb"] is not None and c_last["post_share_rss_mb"] is not None:
            per_cycle_rss_delta_mb = round(
                (c_last["post_share_rss_mb"] - c1["post_share_rss_mb"]) / denom, 2
            )
        per_cycle_fd_delta = round(
            (c_last["fds"]["total"] - c1["fds"]["total"]) / denom, 2
        )
        smaps_diff = diff_smaps(c1["smaps"], c_last["smaps"])
        fds_diff = diff_fds(c1["fds"], c_last["fds"])
        pipewire_memfd_delta_mb = smaps_diff["pipewire_memfd_delta_mb"]

        leak_diff_path = out_dir / "leak_diff.txt"
        diff_lines: List[str] = [
            f"Ratrix Multi-Cycle Leak Diff (Cycle 1 vs Cycle {len(cycle_records)})",
            f"cold_init_rss_delta_mb   : {cold_init_rss_delta_mb}",
            f"per_cycle_rss_delta_mb   : {per_cycle_rss_delta_mb}",
            f"per_cycle_fd_delta       : {per_cycle_fd_delta}",
            f"pipewire_memfd_delta_mb  : {pipewire_memfd_delta_mb}",
            "",
            f"=== FD Diff (delta_total={fds_diff['delta_total']:+d}) ===",
        ]
        if fds_diff["entries"]:
            for d_cnt, cat in fds_diff["entries"]:
                diff_lines.append(f"{d_cnt:+6d}  {cat}")
        else:
            diff_lines.append("(no FD count changes)")
        diff_lines.append("")
        diff_lines.append("=== /proc/<pid>/smaps Diff (delta_rss_mb, delta_vsz_mb, mapping) ===")
        if smaps_diff["entries"]:
            for d_rss, d_vsz, mapping in smaps_diff["entries"]:
                diff_lines.append(f"{d_rss:+9.3f} MB RSS  {d_vsz:+9.3f} MB VSZ  {mapping}")
        else:
            diff_lines.append("(no smaps RSS/VSZ changes)")
        leak_diff_path.write_text("\n".join(diff_lines) + "\n", encoding="utf-8")

    screenshare_publishes: List[Dict[str, Any]] = parsed_snapshot["screenshare_publishes"]
    screenshare_backend: Optional[str] = (
        screenshare_publishes[-1].get("backend") if screenshare_publishes else None
    )

    if mode == "interactive":
        peak_gpu_enc_pct = max_metric("gpu_enc_pct", phase_filter="SHARING_SAMPLING")
        peak_gpu_enc_overall_pct = max_metric("gpu_enc_pct")
    else:
        peak_gpu_enc_pct = max_metric("gpu_enc_pct")
        peak_gpu_enc_overall_pct = peak_gpu_enc_pct

    checks: List[Dict[str, Any]] = []

    def add_check(name: str, passed: bool, detail: str, required: bool = True) -> None:
        checks.append(
            {
                "name": name,
                "status": "PASS" if passed else ("FAIL" if required else "INFO"),
                "required": required,
                "detail": detail,
            }
        )

    add_check(
        "audit_reader_healthy",
        reader_error_snapshot is None,
        "ok" if reader_error_snapshot is None else f"reader_loop exception: {reader_error_snapshot}",
    )
    add_check(
        "hw_capabilities_logged",
        parsed_snapshot["t_hw_caps_s"] is not None,
        f"t={parsed_snapshot['t_hw_caps_s']}s, gpus={parsed_snapshot['gpus']}",
    )
    if args.max_sync_secs is not None:
        sync_ok = sync_duration_s is not None and sync_duration_s <= args.max_sync_secs
        add_check(
            "sync_duration_within_limit",
            sync_ok,
            f"sync_duration_s={sync_duration_s} <= max_sync_secs={args.max_sync_secs}",
        )
    if args.require_nvenc:
        has_nvenc_backend = nvenc_runtime_backend_satisfied(parsed_snapshot)
        has_nvenc_h264 = any("Nvenc" in e and "H264" in e for e in parsed_snapshot["encoders"])
        add_check(
            "nvenc_runtime_backend",
            has_nvenc_backend,
            (
                f"runtime_backends={parsed_snapshot['runtime_backends']}, "
                f"hw_probe_deferred={bool(parsed_snapshot.get('hw_probe_deferred'))}, "
                f"encoders={parsed_snapshot['encoders']}"
            ),
        )
        add_check(
            "nvenc_h264_encoder",
            has_nvenc_h264,
            f"encoders={parsed_snapshot['encoders']}",
        )

    graceful_ok = (
        exit_code == 0
        if sent_signal is None
        else (not forced_kill and exit_code in (0, -signal.SIGINT, -signal.SIGTERM))
    )
    exit_detail = (
        f"exit_code={exit_code}"
        if sent_signal is None
        else f"exit_code={exit_code} (signal={sent_signal}, forced_kill={forced_kill})"
    )
    add_check(
        "graceful_exit",
        graceful_ok,
        exit_detail,
    )
    if post_exit_pw_nodes is not None:
        add_check(
            "post_exit_pipewire_clean",
            post_exit_pipewire_clean_passed(post_exit_pw_nodes, baseline_pw_nodes),
            f"post_exit_pw_ratrix_nodes={post_exit_pw_nodes} (baseline={baseline_pw_nodes})",
        )

    if mode == "interactive":
        if screenshare_publishes:
            backends = [p.get("backend") for p in screenshare_publishes]
            add_check(
                "screenshare_published",
                True,
                f"count={len(screenshare_publishes)}, backends={backends}",
            )
        else:
            add_check(
                "screenshare_published",
                False,
                "No screenshare started during interactive session",
            )
        if args.require_nvenc:
            backends = [p.get("backend") for p in screenshare_publishes]
            add_check(
                "screenshare_backend_nvenc",
                any(b == "Nvenc" for b in backends),
                f"backends={backends}",
            )
            if peak_gpu_enc_pct is None:
                add_check(
                    "gpu_nvenc_engine_active",
                    False,
                    "peak_enc=N/A during SHARING_SAMPLING (nvidia-smi unavailable or unsupported)",
                )
            else:
                add_check(
                    "gpu_nvenc_engine_active",
                    peak_gpu_enc_pct > 0.0,
                    f"peak_enc={peak_gpu_enc_pct}% during SHARING_SAMPLING",
                )
        if check_post_share_rss:
            stopped_ok = (
                parsed_snapshot["t_screenshare_stop_completed_s"] is not None
                and len(parsed_snapshot["screenshare_stop_lines"]) >= args.share_cycles
            )
            add_check(
                "screenshare_stopped",
                stopped_ok,
                (
                    f"stops={len(parsed_snapshot['screenshare_stop_lines'])}/{args.share_cycles}, "
                    f"t_first_stop={parsed_snapshot['t_screenshare_stop_completed_s']}s"
                ),
            )
            post_share_rss_tolerance_mb = resolve_post_share_rss_tolerance_mb(
                args.post_share_rss_tolerance_mb, parsed_snapshot
            )
            rss_recovered, _, rss_detail = evaluate_post_share_rss_recovery(
                in_call_baseline_rss_mb,
                stop_1_rss_mb,
                post_share_rss_tolerance_mb,
            )
            add_check(
                "post_share_rss_recovered",
                rss_recovered,
                rss_detail,
            )

        if args.share_cycles >= 2:
            cycles_complete = len(cycle_records) >= args.share_cycles
            rss_leak_ok, _, rss_leak_detail = evaluate_per_cycle_rss_leak(
                cycle_records,
                args.share_cycles,
                args.per_cycle_rss_tolerance_mb,
            )
            add_check(
                "per_cycle_rss_leak_within_limit",
                rss_leak_ok,
                rss_leak_detail,
            )

            if per_cycle_fd_delta is not None and cycles_complete:
                fd_leak_ok = per_cycle_fd_delta <= args.per_cycle_fd_tolerance
                fd_leak_detail = (
                    f"per_cycle_fd_delta={per_cycle_fd_delta} <= "
                    f"tolerance={args.per_cycle_fd_tolerance} "
                    f"(cycles={len(cycle_records)}/{args.share_cycles})"
                )
            else:
                fd_leak_ok = False
                fd_leak_detail = (
                    f"completed_cycles={len(cycle_records)}/{args.share_cycles}, "
                    f"per_cycle_fd_delta={per_cycle_fd_delta}"
                )
            add_check(
                "per_cycle_fd_leak_within_limit",
                fd_leak_ok,
                fd_leak_detail,
            )

            if pipewire_memfd_delta_mb is not None and cycles_complete:
                pw_memfd_ok = pipewire_memfd_delta_mb <= 1.0
                pw_memfd_detail = (
                    f"pipewire_memfd_delta={pipewire_memfd_delta_mb} MB <= 1.0 MB"
                )
            else:
                pw_memfd_ok = False
                pw_memfd_detail = (
                    f"completed_cycles={len(cycle_records)}/{args.share_cycles}, "
                    f"pipewire_memfd_delta={pipewire_memfd_delta_mb}"
                )
            add_check(
                "pipewire_memfd_no_leak",
                pw_memfd_ok,
                pw_memfd_detail,
            )

    checks.extend(
        evaluate_v030_checks(
            parsed_snapshot=parsed_snapshot,
            post_stop_pw_snapshots=post_stop_pw_snapshots,
            post_exit_pw_info=post_exit_pw_info,
            expect_screenshare_audio=bool(args.expect_screenshare_audio),
            expect_voice_note=bool(args.expect_voice_note),
            exit_code=exit_code,
            sent_signal=sent_signal,
        )
    )
    checks.extend(
        evaluate_v031_checks(
            parsed_snapshot=parsed_snapshot,
        )
    )
    checks.extend(
        evaluate_rtc_log_checks(
            parsed_snapshot=parsed_snapshot,
        )
    )

    rss_series = [s["rss_mb"] for s in samples if s["rss_mb"] is not None]
    initial_rss_mb = rss_series[0] if rss_series else None
    final_rss_mb = rss_series[-1] if rss_series else None
    rss_delta_mb = (
        round(final_rss_mb - initial_rss_mb, 2)
        if initial_rss_mb is not None and final_rss_mb is not None
        else None
    )
    private_dirty_series = [
        s["private_dirty_mb"]
        for s in samples
        if s["private_dirty_mb"] is not None
    ]
    final_private_dirty_mb = private_dirty_series[-1] if private_dirty_series else None
    fd_series = [s["open_fds"] for s in samples if s["open_fds"] is not None]
    initial_open_fds = fd_series[0] if fd_series else None
    final_open_fds = fd_series[-1] if fd_series else None
    open_fd_delta = (
        int(final_open_fds - initial_open_fds)
        if initial_open_fds is not None and final_open_fds is not None
        else None
    )
    pw_node_delta = (
        int(post_exit_pw_nodes - baseline_pw_nodes)
        if post_exit_pw_nodes is not None and baseline_pw_nodes is not None
        else None
    )
    session_pw_memfd_delta_mb: Optional[float] = None
    if initial_smaps is not None and final_smaps is not None:
        session_pw_memfd_delta_mb = diff_smaps(initial_smaps, final_smaps)[
            "pipewire_memfd_delta_mb"
        ]
    startup_to_sync_ms = (
        round(parsed_snapshot["t_first_sync_response_s"] * 1000.0, 1)
        if parsed_snapshot["t_first_sync_response_s"] is not None
        else None
    )
    hw_encoders_detected = [
        e for e in parsed_snapshot["encoders"] if not str(e).startswith("Software")
    ]
    audio_started_count = len(parsed_snapshot["screenshare_audio_started_events"])
    audio_stopped_count = len(parsed_snapshot["screenshare_audio_stopped_events"])
    shutdown_actor_observed = parsed_snapshot["t_shutdown_actor_s"] is not None

    phases_report = {
        "timestamps_s": phase_ts_snapshot,
        "durations_s": {
            "boot_to_hw_s": boot_to_hw_s,
            "sync_duration_s": sync_duration_s,
            "call_connect_duration_s": call_connect_duration_s,
            "portal_pick_duration_s": portal_pick_duration_s,
            "sharing_sample_duration_s": sharing_sample_duration_s,
            "post_share_sample_duration_s": post_share_sample_duration_s,
        },
    }

    cycles_report = [
        {
            "cycle": rec["cycle"],
            "post_share_rss_mb": rec["post_share_rss_mb"],
            "sharing_peak_rss_mb": rec["sharing_peak_rss_mb"],
            "open_fds_total": rec["fds"]["total"],
            "fds_by_category": rec["fds"]["by_category"],
        }
        for rec in cycle_records
    ]

    leak_analysis_report: Optional[Dict[str, Any]] = None
    if mode == "interactive" and args.share_cycles >= 2:
        leak_analysis_report = {
            "configured_share_cycles": args.share_cycles,
            "completed_share_cycles": len(cycle_records),
            "cold_init_rss_delta_mb": cold_init_rss_delta_mb,
            "per_cycle_rss_delta_mb": per_cycle_rss_delta_mb,
            "per_cycle_fd_delta": per_cycle_fd_delta,
            "pipewire_memfd_delta_mb": pipewire_memfd_delta_mb,
            "top_smaps_deltas": (
                [
                    {"delta_rss_mb": d_rss, "delta_vsz_mb": d_vsz, "mapping": m}
                    for d_rss, d_vsz, m in smaps_diff["entries"][:10]
                ]
                if smaps_diff is not None
                else []
            ),
            "fd_deltas": (
                {
                    "delta_total": fds_diff["delta_total"],
                    "by_category": [
                        {"delta_count": d_cnt, "category": cat}
                        for d_cnt, cat in fds_diff["entries"]
                    ],
                }
                if fds_diff is not None
                else None
            ),
            "leak_diff_path": str(leak_diff_path) if leak_diff_path is not None else None,
        }

    report = {
        "timestamp": ts_label,
        "mode": mode,
        "local_stack": bool(args.local_stack),
        "xdg_root": str(Path(args.xdg_root).resolve()) if args.xdg_root else None,
        "binary": str(bin_path),
        "out_dir": str(out_dir),
        "exit_code": exit_code,
        "interrupted": interrupted,
        "ceiling_hit": ceiling_hit,
        "reader_error": reader_error_snapshot,
        "milestones": parsed_snapshot,
        "phases": phases_report,
        "screenshare_publishes": screenshare_publishes,
        "cycles": cycles_report,
        "leak_analysis": leak_analysis_report,
        "pipewire": {
            "baseline": baseline_pw_info,
            "post_stop_snapshots": post_stop_pw_snapshots,
            "post_exit": post_exit_pw_info,
        },
        "summary": {
            "sample_count": len(samples),
            "boot_to_hw_s": boot_to_hw_s,
            "sync_duration_s": sync_duration_s,
            "startup_to_sync_ms": startup_to_sync_ms,
            "call_connect_duration_s": call_connect_duration_s,
            "portal_pick_duration_s": portal_pick_duration_s,
            "hardware_encoders_detected": hw_encoders_detected,
            "runtime_backends": parsed_snapshot["runtime_backends"],
            "screenshare_backend": screenshare_backend,
            "screenshare_video_started": len(screenshare_publishes),
            "screenshare_video_stopped": len(parsed_snapshot["screenshare_stop_lines"]),
            "screenshare_audio_started": audio_started_count,
            "screenshare_audio_stopped": audio_stopped_count,
            "encoder_fatal_errors": len(parsed_snapshot["encoder_fatal_errors"]),
            "voice_note_events": len(parsed_snapshot["voice_note_events"]),
            "voice_note_errors": len(parsed_snapshot["voice_note_errors"]),
            "shutdown_actor_observed": shutdown_actor_observed,
            "t_shutdown_actor_s": parsed_snapshot["t_shutdown_actor_s"],
            "initial_rss_mb": initial_rss_mb,
            "peak_rss_mb": max_metric("rss_mb"),
            "final_rss_mb": final_rss_mb,
            "rss_delta_mb": rss_delta_mb,
            "in_call_baseline_rss_mb": in_call_baseline_rss_mb,
            "sharing_peak_rss_mb": sharing_peak_rss_mb,
            "sharing_peak_private_dirty_mb": sharing_peak_private_dirty_mb,
            "stop_1_rss_mb": stop_1_rss_mb,
            "post_share_rss_mb": post_share_rss_mb,
            "cold_init_rss_delta_mb": cold_init_rss_delta_mb,
            "peak_private_dirty_mb": max_metric("private_dirty_mb"),
            "final_private_dirty_mb": final_private_dirty_mb,
            "in_call_baseline_private_dirty_mb": in_call_baseline_private_dirty_mb,
            "in_call_baseline_proc_vram_mb": in_call_baseline_proc_vram_mb,
            "peak_proc_vram_mb": peak_proc_vram_mb,
            "avg_cpu_pct": mean_metric("cpu_pct"),
            "idle_steady_avg_cpu_pct": compute_idle_steady_avg_cpu_pct(samples),
            "peak_cpu_pct": max_metric("cpu_pct"),
            "peak_threads": max_metric("threads"),
            "initial_open_fds": initial_open_fds,
            "peak_open_fds": max_metric("open_fds"),
            "final_open_fds": final_open_fds,
            "open_fd_delta": open_fd_delta,
            "session_pipewire_memfd_delta_mb": session_pw_memfd_delta_mb,
            "pw_node_delta": pw_node_delta,
            "peak_gpu_enc_pct": peak_gpu_enc_pct,
            "peak_gpu_enc_overall_pct": peak_gpu_enc_overall_pct,
            "peak_gpu_dec_pct": max_metric("gpu_dec_pct"),
            "baseline_vram_mb": baseline_vram_mb,
            "post_exit_vram_mb": post_exit_vram_mb,
            "vram_delta_mb": vram_delta_mb,
            "post_exit_pw_ratrix_nodes": post_exit_pw_nodes,
            "post_exit_pw_screenshare_audio_nodes": (
                post_exit_pw_info["screenshare_audio_nodes"]
                if post_exit_pw_info is not None
                else None
            ),
            "post_exit_pw_voice_note_mic_nodes": (
                post_exit_pw_info["voice_note_mic_nodes"]
                if post_exit_pw_info is not None
                else None
            ),
        },
        "checks": checks,
    }
    if args.enforce_v040_budgets:
        checks.extend(
            evaluate_v040_budget_checks(
                mode=mode,
                summary=report["summary"],
                max_idle_rss_mb=args.max_idle_rss_mb,
                max_idle_private_dirty_mb=args.max_idle_private_dirty_mb,
                max_idle_threads=args.max_idle_threads,
                max_idle_cpu_pct=args.max_idle_cpu_pct,
                max_voice_rss_mb=args.max_voice_rss_mb,
                max_voice_proc_vram_mb=args.max_voice_proc_vram_mb,
                max_sharing_rss_mb=args.max_sharing_rss_mb,
                max_sharing_private_dirty_mb=args.max_sharing_private_dirty_mb,
            )
        )
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    def fmt_secs(val: Optional[float]) -> str:
        return f"{val}s" if val is not None else "N/A"

    print("\n=== Ratrix Live Audit Scorecard (v0.4.0) ===")
    print(f"Mode      : {mode}" + (" [local-stack]" if args.local_stack else ""))
    if args.xdg_root:
        print(f"XDG Root  : {Path(args.xdg_root).resolve()}")
    print(f"Artifacts : {out_dir}")
    print(f"Samples   : {len(samples)} (0.5s interval)")
    print(
        f"Phases    : boot_to_hw={fmt_secs(boot_to_hw_s)}, "
        f"sync={fmt_secs(sync_duration_s)}, "
        f"startup_to_sync={startup_to_sync_ms if startup_to_sync_ms is not None else 'N/A'} ms, "
        f"call_connect={fmt_secs(call_connect_duration_s)}, "
        f"portal_pick={fmt_secs(portal_pick_duration_s)}"
    )
    print(
        f"Sync      : start={fmt_secs(parsed_snapshot['t_sliding_sync_start_s'])}, "
        f"first_resp={fmt_secs(parsed_snapshot['t_first_sync_response_s'])}, "
        f"decrypt_warns={parsed_snapshot['decrypt_warning_count']}"
    )
    print(
        f"Encoders  : backends={parsed_snapshot['runtime_backends']}, "
        f"hw={hw_encoders_detected or 'none (software fallback)'}, "
        f"fatal_errors={len(parsed_snapshot['encoder_fatal_errors'])}"
    )
    print(
        f"Resources : peak_rss={report['summary']['peak_rss_mb']} MB, "
        f"final_rss={final_rss_mb} MB (delta={rss_delta_mb} MB), "
        f"avg_cpu={report['summary']['avg_cpu_pct']}%, "
        f"peak_threads={report['summary']['peak_threads']}, "
        f"fds={initial_open_fds}->{final_open_fds} (delta={open_fd_delta}, peak={report['summary']['peak_open_fds']})"
    )
    print(
        f"PipeWire  : memfd_delta={session_pw_memfd_delta_mb} MB, "
        f"pw_delta={pw_node_delta}, "
        f"post_exit_total={post_exit_pw_nodes}, "
        f"post_exit_ss_audio={report['summary']['post_exit_pw_screenshare_audio_nodes']}, "
        f"post_exit_vn_mic={report['summary']['post_exit_pw_voice_note_mic_nodes']}"
    )
    if mode == "interactive" and check_post_share_rss:
        print(
            f"RSS Recov : stop_1={stop_1_rss_mb} MB, "
            f"baseline={in_call_baseline_rss_mb} MB, "
            f"cold_init_delta={cold_init_rss_delta_mb} MB "
            f"(tolerance={resolve_post_share_rss_tolerance_mb(args.post_share_rss_tolerance_mb, parsed_snapshot)} MB), "
            f"sharing_peak={sharing_peak_rss_mb} MB, "
            f"post_share={post_share_rss_mb} MB"
        )
    if mode == "interactive" and args.share_cycles >= 2:
        print(
            f"Leak Diff : cold_init={cold_init_rss_delta_mb} MB, "
            f"per_cycle_rss={per_cycle_rss_delta_mb} MB, "
            f"per_cycle_fd={per_cycle_fd_delta}, "
            f"pw_memfd={pipewire_memfd_delta_mb} MB"
        )
        if smaps_diff is not None and smaps_diff["entries"]:
            top5 = ", ".join(
                f"{d_rss:+.2f}MB({m})" for d_rss, _, m in smaps_diff["entries"][:5]
            )
            print(f"  top5 smaps: {top5}")
    print(
        f"GPU/VRAM  : peak_enc={peak_gpu_enc_pct}%"
        + (" (SHARING_SAMPLING)" if mode == "interactive" else "")
        + f", peak_dec={report['summary']['peak_gpu_dec_pct']}%, "
        f"vram_delta={vram_delta_mb} MB"
    )
    if screenshare_publishes:
        ss_summary = ", ".join(
            f"{p.get('backend') or '?'}({p.get('codec') or '?'}@{p.get('fps') or '?'}fps/{p.get('bitrate_bps') or '?'}bps)"
            for p in screenshare_publishes
        )
    else:
        ss_summary = "none"
    print(
        f"Screenshare: backend={screenshare_backend or 'none'}, "
        f"video_cycles={len(screenshare_publishes)}/{len(parsed_snapshot['screenshare_stop_lines'])}, "
        f"audio_cycles={audio_started_count}/{audio_stopped_count}, publishes={ss_summary}"
    )
    print(
        f"Shutdown  : exit_code={exit_code}, "
        f"ShutdownActor={'YES (t=' + str(parsed_snapshot['t_shutdown_actor_s']) + 's)' if shutdown_actor_observed else 'NO'}"
    )
    print("-" * 72)
    all_ok = True
    for chk in checks:
        print(f"[{chk['status']:4s}] {chk['name']:<36s} {chk['detail']}")
        if chk["required"] and chk["status"] != "PASS":
            all_ok = False
    print("-" * 72)
    print(f"OVERALL   : {'PASS' if all_ok else 'FAIL'}")
    print(
        "Note      : Automated resource checks do not verify remote browser media "
        "playback/audio quality (manual verification still required)."
    )

    return 0 if all_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
