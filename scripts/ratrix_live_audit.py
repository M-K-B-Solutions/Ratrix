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
import threading
import time
import traceback
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


CLK_TCK = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100
ANSI_ESCAPE_RE = re.compile(r"\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])")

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


def count_pipewire_ratrix_nodes(pid: Optional[int]) -> Optional[int]:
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

    count = 0
    cur_id: Optional[str] = None
    cur_props: Dict[str, str] = {}

    def flush() -> None:
        nonlocal count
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
        kw_match = "ratrix" in haystack
        if pid_match or kw_match:
            count += 1

    for raw in res.stdout.splitlines():
        line = raw.strip()
        if line.startswith("id "):
            flush()
            cur_id = line.split(",", 1)[0].replace("id ", "").strip()
            cur_props = {}
        elif "=" in line and cur_id is not None:
            k, v = line.split("=", 1)
            cur_props[k.strip()] = v.strip().strip('"')
    flush()
    return count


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
        default=85.0,
        help="Allowed Cycle 1 cold-init RSS delta in MB above in-call baseline after stopping screenshare (default: 85.0)",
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
        default=25.0,
        help="Max allowed average RSS growth in MB per additional screenshare cycle (default: 25.0)",
    )
    p.add_argument(
        "--per-cycle-fd-tolerance",
        type=int,
        default=6,
        help="Max allowed average open FD growth per additional screenshare cycle (default: 6)",
    )
    args = p.parse_args(argv)
    if args.share_cycles < 1:
        p.error("--share-cycles must be >= 1")
    return args


def _diff_opt(end_s: Optional[float], start_s: Optional[float]) -> Optional[float]:
    if end_s is None or start_s is None:
        return None
    return round(max(0.0, end_s - start_s), 3)


def main(argv: Optional[List[str]] = None) -> int:
    args = parse_args(argv)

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
    out_dir = Path(f"/tmp/ratrix-audit-{ts_label}")
    out_dir.mkdir(parents=True, exist_ok=True)
    log_path = out_dir / "ratrix.log"
    csv_path = out_dir / "metrics.csv"
    report_path = out_dir / "report.json"

    _, _, _, baseline_vram_mb = sample_nvidia_smi()
    baseline_pw_nodes = count_pipewire_ratrix_nodes(None)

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

    parsed: Dict[str, Any] = {
        "t_hw_caps_s": None,
        "t_sliding_sync_start_s": None,
        "t_first_sync_response_s": None,
        "t_screenshare_stop_completed_s": None,
        "decrypt_warning_count": 0,
        "gpus": [],
        "runtime_backends": [],
        "encoders": [],
        "screenshare_publishes": [],
        "nvenc_screenshare_publish_lines": [],
        "screenshare_stop_lines": [],
    }
    log_lines: List[str] = []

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
                        transition_state_locked(
                            "SYNCING",
                            elapsed,
                            "Matrix sync started...",
                        )

                    if (
                        "Initial Matrix sync topology ready" in clean
                        or "initial sliding sync" in clean.lower()
                    ):
                        if parsed["t_first_sync_response_s"] is None:
                            parsed["t_first_sync_response_s"] = round(elapsed, 3)
                        transition_state_locked(
                            "READY_WAIT_CALL",
                            elapsed,
                            "Sync done. Join a voice channel in Ratrix...",
                        )

                    if "LiveKit call join started" in clean:
                        transition_state_locked(
                            "CONNECTING_CALL",
                            elapsed,
                            "Joining LiveKit voice call...",
                        )

                    if "LiveKit room connected" in clean:
                        transition_state_locked(
                            "IN_CALL_WAIT_SHARE",
                            elapsed,
                            "Call connected. Start screenshare in Ratrix...",
                        )

                    if "ScreenCast portal session requested" in clean:
                        transition_state_locked(
                            "PORTAL_PICKING",
                            elapsed,
                            "Choose your monitor/window in KDE...",
                        )

                    if "Failed to decrypt a room event" in clean:
                        parsed["decrypt_warning_count"] += 1

                    if "Publishing LiveKit screenshare video track" in clean:
                        entry = parse_screenshare_publish_line(clean, redacted, elapsed)
                        parsed["screenshare_publishes"].append(entry)
                        if entry.get("backend") == "Nvenc" or "backend=Nvenc" in clean:
                            parsed["nvenc_screenshare_publish_lines"].append(redacted)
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

                    if "StopScreenshare teardown completed" in clean:
                        if parsed["t_screenshare_stop_completed_s"] is None:
                            parsed["t_screenshare_stop_completed_s"] = round(elapsed, 3)
                        parsed["screenshare_stop_lines"].append(redacted)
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
        nonlocal prev_ticks, prev_wall
        now = time.monotonic()
        elapsed = now - start_mono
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
    post_exit_pw_nodes = count_pipewire_ratrix_nodes(None)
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
        has_nvenc_backend = any("Nvenc" in b for b in parsed_snapshot["runtime_backends"])
        has_nvenc_h264 = any("Nvenc" in e and "H264" in e for e in parsed_snapshot["encoders"])
        add_check(
            "nvenc_runtime_backend",
            has_nvenc_backend,
            f"runtime_backends={parsed_snapshot['runtime_backends']}",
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
            post_exit_pw_nodes == 0,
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
            rss_recovered, _, rss_detail = evaluate_post_share_rss_recovery(
                in_call_baseline_rss_mb,
                stop_1_rss_mb,
                args.post_share_rss_tolerance_mb,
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
        "summary": {
            "sample_count": len(samples),
            "boot_to_hw_s": boot_to_hw_s,
            "sync_duration_s": sync_duration_s,
            "call_connect_duration_s": call_connect_duration_s,
            "portal_pick_duration_s": portal_pick_duration_s,
            "screenshare_backend": screenshare_backend,
            "peak_rss_mb": max_metric("rss_mb"),
            "in_call_baseline_rss_mb": in_call_baseline_rss_mb,
            "sharing_peak_rss_mb": sharing_peak_rss_mb,
            "stop_1_rss_mb": stop_1_rss_mb,
            "post_share_rss_mb": post_share_rss_mb,
            "cold_init_rss_delta_mb": cold_init_rss_delta_mb,
            "avg_cpu_pct": mean_metric("cpu_pct"),
            "peak_cpu_pct": max_metric("cpu_pct"),
            "peak_threads": max_metric("threads"),
            "peak_open_fds": max_metric("open_fds"),
            "peak_gpu_enc_pct": peak_gpu_enc_pct,
            "peak_gpu_enc_overall_pct": peak_gpu_enc_overall_pct,
            "peak_gpu_dec_pct": max_metric("gpu_dec_pct"),
            "baseline_vram_mb": baseline_vram_mb,
            "post_exit_vram_mb": post_exit_vram_mb,
            "vram_delta_mb": vram_delta_mb,
            "post_exit_pw_ratrix_nodes": post_exit_pw_nodes,
        },
        "checks": checks,
    }
    report_path.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")

    def fmt_secs(val: Optional[float]) -> str:
        return f"{val}s" if val is not None else "N/A"

    print("\n=== Ratrix Live Audit Scorecard ===")
    print(f"Mode      : {mode}")
    print(f"Artifacts : {out_dir}")
    print(f"Samples   : {len(samples)} (0.5s interval)")
    print(
        f"Phases    : boot_to_hw={fmt_secs(boot_to_hw_s)}, "
        f"sync={fmt_secs(sync_duration_s)}, "
        f"call_connect={fmt_secs(call_connect_duration_s)}, "
        f"portal_pick={fmt_secs(portal_pick_duration_s)}"
    )
    print(
        f"Sync      : start={fmt_secs(parsed_snapshot['t_sliding_sync_start_s'])}, "
        f"first_resp={fmt_secs(parsed_snapshot['t_first_sync_response_s'])}, "
        f"decrypt_warns={parsed_snapshot['decrypt_warning_count']}"
    )
    print(
        f"Resources : peak_rss={report['summary']['peak_rss_mb']} MB, "
        f"avg_cpu={report['summary']['avg_cpu_pct']}%, "
        f"peak_threads={report['summary']['peak_threads']}, "
        f"peak_fds={report['summary']['peak_open_fds']}, "
        f"post_exit_pw={post_exit_pw_nodes}"
    )
    if mode == "interactive" and check_post_share_rss:
        print(
            f"RSS Recov : stop_1={stop_1_rss_mb} MB, "
            f"baseline={in_call_baseline_rss_mb} MB, "
            f"cold_init_delta={cold_init_rss_delta_mb} MB "
            f"(tolerance={args.post_share_rss_tolerance_mb} MB), "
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
    print(f"Screenshare: backend={screenshare_backend or 'none'}, count={len(screenshare_publishes)}, publishes={ss_summary}")
    print("-" * 72)
    all_ok = True
    for chk in checks:
        print(f"[{chk['status']:4s}] {chk['name']:<26s} {chk['detail']}")
        if chk["required"] and chk["status"] != "PASS":
            all_ok = False
    print("-" * 72)
    print(f"OVERALL   : {'PASS' if all_ok else 'FAIL'}")

    return 0 if all_ok else 1


if __name__ == "__main__":
    raise SystemExit(main())
