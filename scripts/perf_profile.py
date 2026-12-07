#!/usr/bin/env python3
"""Zero-dependency Linux performance & action-correlation profiler for Ratrix.

Uses Python 3 standard library only. Launches Ratrix (or a self-test subprocess),
streams and redacts combined stdout/stderr, samples Linux /proc telemetry,
optional nvidia-smi GPU/VRAM metrics, and optional PipeWire nodes, correlates
automatic log events and interactive terminal markers with grouped /proc/<pid>/smaps
snapshots, and emits report.md, metrics.csv, and raw_redacted.log.
"""

from __future__ import annotations

import argparse
import csv
import datetime as dt
import os
import queue
import re
import select
import shutil
import signal
import statistics
import subprocess
import sys
import threading
import time
from dataclasses import dataclass, field
from pathlib import Path
from typing import Dict, List, Optional, Tuple

try:
    import termios
    import tty
except ImportError:  # pragma: no cover
    termios = None  # type: ignore[assignment]
    tty = None  # type: ignore[assignment]


CLK_TCK = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100

INTERACTIVE_MARKERS: Dict[str, str] = {
    "1": "idle_chat",
    "2": "browse_scroll",
    "3": "voice_joined",
    "4": "share_active",
    "5": "preview_hidden",
    "6": "share_stopped",
    "7": "call_left",
    "8": "post_call_idle",
}

AUTO_LOG_MARKERS: List[Tuple[str, str]] = [
    ("Launching foreground GPUI shell", "app_launch"),
    ("starting native Sliding Sync", "sync_start"),
    ("Sending POST /sfu/get", "call_join"),
    ("Publishing LiveKit screenshare video track", "screenshare_start"),
    ("UI local screenshare preview watching toggled", "preview_toggled"),
    ("UI Stop Share triggered", "screenshare_stop_ui"),
    ("StopScreenshare teardown completed", "screenshare_teardown_done"),
    ("XDG ScreenCast portal session.close() completed", "portal_closed"),
    ("LeaveCall teardown completed", "call_left"),
    ("ratrix-core actor executing ShutdownActor", "shutdown"),
]

BUCKET_ORDER: List[str] = [
    "Heap / Anonymous Arenas",
    "NVIDIA / Vulkan / DRM / GPU Driver",
    "PipeWire / MemFd / Shared Memory",
    "Ratrix Binary & Code",
    "Other Shared Libraries",
    "Thread Stacks",
    "Other / Mapped Files",
]

ANSI_ESCAPE_RE = re.compile(r"\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])")

# Defensive redaction rules preserving key labels while scrubbing secrets.
REDACT_PATTERNS: List[Tuple[re.Pattern[str], str]] = [
    # JSON fields: "access_token": "...", "jwt": "...", "password": "...", "authorization": "..."
    (
        re.compile(
            r'(?i)("?(?:access_token|refresh_token|jwt|password|authorization)"?\s*:\s*")([^"]*)(")'
        ),
        r"\1[REDACTED]\3",
    ),
    # Authorization header / field with Bearer
    (
        re.compile(r"(?i)(authorization\s*[:=]\s*[\"']?Bearer\s+)([^\s\"',;}\]&]+)"),
        r"\1[REDACTED]",
    ),
    # Standalone Bearer <token>
    (
        re.compile(r"(?i)\b(Bearer\s+)([A-Za-z0-9._~+/=-]{4,})"),
        r"\1[REDACTED]",
    ),
    # Key=value or Key: value for access_token, jwt, password, authorization (excluding Bearer prefix)
    (
        re.compile(
            r"(?i)\b(access_token|refresh_token|jwt|password|authorization)(\s*[:=]\s*[\"']?)(?!Bearer\b)([^\s\"',;}\]&]+)"
        ),
        r"\1\2[REDACTED]",
    ),
    # Unkeyed compact JWS/JWT tokens (eyJ...)
    (
        re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]*"),
        "[REDACTED_JWT]",
    ),
]


def redact_log_line(line: str) -> str:
    """Redact sensitive tokens and credentials from a log line."""
    out = line
    for pattern, repl in REDACT_PATTERNS:
        out = pattern.sub(repl, out)
    return out


def strip_ansi(text: str) -> str:
    """Remove ANSI escape sequences for clean log matching."""
    return ANSI_ESCAPE_RE.sub("", text)


def format_ts(epoch: float) -> str:
    """Format an epoch timestamp as YYYY-MM-DD HH:MM:SS.mmm."""
    d = dt.datetime.fromtimestamp(epoch)
    return d.strftime("%Y-%m-%d %H:%M:%S.") + f"{int(d.microsecond / 1000):03d}"


def format_iso(epoch: float) -> str:
    """Format an epoch timestamp as ISO-8601 with milliseconds."""
    d = dt.datetime.fromtimestamp(epoch)
    return d.strftime("%Y-%m-%dT%H:%M:%S.") + f"{int(d.microsecond / 1000):03d}"


@dataclass
class SmapsBucketStats:
    rss_kb: int = 0
    anonymous_kb: int = 0
    private_dirty_kb: int = 0
    private_clean_kb: int = 0
    shared_clean_kb: int = 0
    pss_kb: int = 0
    swap_kb: int = 0
    mapping_count: int = 0


@dataclass
class MappingEntry:
    addr: str
    perms: str
    pathname: str
    bucket: str
    rss_kb: int
    anonymous_kb: int
    private_dirty_kb: int
    pss_kb: int


@dataclass
class SmapsSnapshot:
    label: str
    timestamp: float
    elapsed_s: float
    total_rss_kb: int
    total_anon_kb: int
    total_priv_dirty_kb: int
    buckets: Dict[str, SmapsBucketStats]
    top_mappings: List[MappingEntry]


@dataclass
class ThreadCpu:
    tid: int
    name: str
    cpu_pct: float


@dataclass
class Sample:
    timestamp: float
    elapsed_s: float
    marker: str
    rss_kb: int
    pss_kb: int
    anonymous_kb: int
    private_dirty_kb: int
    private_clean_kb: int
    shared_clean_kb: int
    swap_kb: int
    vm_hwm_kb: int
    threads: int
    fds: int
    cpu_pct: float
    top_threads: List[ThreadCpu]
    io_read_bytes: Optional[int]
    io_write_bytes: Optional[int]
    io_rchar: Optional[int]
    io_wchar: Optional[int]
    io_delta_read_bytes: int
    io_delta_write_bytes: int
    vram_mb: Optional[float]
    gpu_util_pct: Optional[float]
    gpu_enc_pct: Optional[float]
    gpu_dec_pct: Optional[float]
    pw_nodes: Optional[int]
    pw_node_names: List[str] = field(default_factory=list)


@dataclass
class EventRecord:
    timestamp: float
    elapsed_s: float
    kind: str  # "auto", "interactive", "lifecycle", "warning"
    label: str
    detail: str
    sample: Optional[Sample] = None
    snapshot: Optional[SmapsSnapshot] = None


def classify_smaps_mapping(pathname: str, perms: str, target_exe: str) -> str:
    """Categorize a single /proc/<pid>/smaps mapping into a diagnostic bucket."""
    clean_path = pathname.replace(" (deleted)", "").strip()
    lower = clean_path.lower()
    base = os.path.basename(lower)

    # 1. GPU / NVIDIA / Vulkan / DRM / dmabuf
    if any(
        tok in lower
        for tok in (
            "libnvidia",
            "libvulkan",
            "/dev/nvidia",
            "/dev/dri",
            "dmabuf",
            "libglx_nvidia",
            "libegl_nvidia",
            "nvidia",
        )
    ):
        return "NVIDIA / Vulkan / DRM / GPU Driver"

    # 2. PipeWire / MemFd / Shared Memory
    if any(tok in lower for tok in ("memfd", "/dev/shm", "libpipewire", "pipewire")):
        return "PipeWire / MemFd / Shared Memory"

    # 3. Thread Stacks
    if "[stack" in lower:
        return "Thread Stacks"

    # 4. Heap / Anonymous Arenas
    if (
        not clean_path
        or "[heap]" in lower
        or "[anon" in lower
    ):
        return "Heap / Anonymous Arenas"

    # 5. Ratrix Binary & Code
    exe_clean = target_exe.replace(" (deleted)", "").strip().lower()
    exe_base = os.path.basename(exe_clean) if exe_clean else ""
    if (exe_clean and lower == exe_clean) or (
        "ratrix" in base and not base.endswith((".db", ".sqlite", ".sqlite3", ".log"))
    ) or (exe_base and base == exe_base and ".so" not in base):
        return "Ratrix Binary & Code"

    # 6. Other Shared Libraries
    if ".so" in base or ".so." in lower:
        return "Other Shared Libraries"

    # 7. Remaining mapped files (fonts, caches, [vdso], [vvar], db files)
    return "Other / Mapped Files"


def parse_smaps_rollup(text: str) -> Dict[str, int]:
    """Parse /proc/<pid>/smaps_rollup key: value kB lines."""
    result: Dict[str, int] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, val = line.split(":", 1)
        parts = val.strip().split()
        if parts and parts[0].isdigit():
            result[key.strip()] = int(parts[0])
    return result


def parse_status(text: str) -> Dict[str, int]:
    """Parse VmHWM, VmRSS, and Threads from /proc/<pid>/status."""
    result: Dict[str, int] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, val = line.split(":", 1)
        key = key.strip()
        if key in ("VmHWM", "VmRSS", "Threads", "RssAnon", "RssFile", "RssShmem"):
            parts = val.strip().split()
            if parts and parts[0].isdigit():
                result[key] = int(parts[0])
    return result


def parse_proc_stat_ticks(text: str) -> Tuple[str, int]:
    """Parse (comm, utime + stime ticks) from /proc/<pid>/stat or task stat."""
    rparen = text.rfind(")")
    lparen = text.find("(")
    if rparen == -1 or lparen == -1 or rparen <= lparen:
        return ("unknown", 0)
    comm = text[lparen + 1 : rparen]
    after = text[rparen + 2 :].split()
    if len(after) <= 12:
        return (comm, 0)
    utime = int(after[11])
    stime = int(after[12])
    return (comm, utime + stime)


def parse_proc_io(text: str) -> Dict[str, int]:
    """Parse /proc/<pid>/io counters."""
    result: Dict[str, int] = {}
    for line in text.splitlines():
        if ":" not in line:
            continue
        key, val = line.split(":", 1)
        val = val.strip()
        if val.isdigit():
            result[key.strip()] = int(val)
    return result


def parse_smaps(
    text: str,
    target_exe: str,
    label: str,
    timestamp: float,
    elapsed_s: float,
) -> SmapsSnapshot:
    """Parse full /proc/<pid>/smaps into grouped buckets and top mappings."""
    buckets: Dict[str, SmapsBucketStats] = {b: SmapsBucketStats() for b in BUCKET_ORDER}
    mappings: List[MappingEntry] = []

    header_re = re.compile(r"^([0-9a-fA-F]+-[0-9a-fA-F]+)\s+([rwxps-]{4})\s+")
    cur_addr = ""
    cur_perms = ""
    cur_path = ""
    cur_fields: Dict[str, int] = {}

    def flush_current() -> None:
        if not cur_addr:
            return
        bucket = classify_smaps_mapping(cur_path, cur_perms, target_exe)
        rss = cur_fields.get("Rss", 0)
        anon = cur_fields.get("Anonymous", 0)
        pdirty = cur_fields.get("Private_Dirty", 0)
        pclean = cur_fields.get("Private_Clean", 0)
        sclean = cur_fields.get("Shared_Clean", 0)
        pss = cur_fields.get("Pss", 0)
        swap = cur_fields.get("Swap", 0)

        st = buckets[bucket]
        st.rss_kb += rss
        st.anonymous_kb += anon
        st.private_dirty_kb += pdirty
        st.private_clean_kb += pclean
        st.shared_clean_kb += sclean
        st.pss_kb += pss
        st.swap_kb += swap
        st.mapping_count += 1

        if rss > 0 or anon > 0 or pdirty > 0:
            mappings.append(
                MappingEntry(
                    addr=cur_addr,
                    perms=cur_perms,
                    pathname=cur_path if cur_path else f"[anon {cur_perms}]",
                    bucket=bucket,
                    rss_kb=rss,
                    anonymous_kb=anon,
                    private_dirty_kb=pdirty,
                    pss_kb=pss,
                )
            )

    for line in text.splitlines():
        m = header_re.match(line)
        if m:
            flush_current()
            parts = line.split(None, 5)
            cur_addr = parts[0]
            cur_perms = parts[1]
            cur_path = parts[5].strip() if len(parts) >= 6 else ""
            cur_fields = {}
        elif ":" in line and cur_addr:
            key, val = line.split(":", 1)
            vparts = val.strip().split()
            if vparts and vparts[0].isdigit():
                cur_fields[key.strip()] = int(vparts[0])

    flush_current()

    mappings.sort(key=lambda e: (e.rss_kb, e.private_dirty_kb), reverse=True)
    total_rss = sum(b.rss_kb for b in buckets.values())
    total_anon = sum(b.anonymous_kb for b in buckets.values())
    total_dirty = sum(b.private_dirty_kb for b in buckets.values())

    return SmapsSnapshot(
        label=label,
        timestamp=timestamp,
        elapsed_s=elapsed_s,
        total_rss_kb=total_rss,
        total_anon_kb=total_anon,
        total_priv_dirty_kb=total_dirty,
        buckets=buckets,
        top_mappings=mappings[:12],
    )


def parse_pw_cli_nodes(text: str, pid: int) -> List[str]:
    """Parse `pw-cli ls Node` output and return matching ratrix/screencast/xdg node labels."""
    matches: List[str] = []
    cur_id: Optional[str] = None
    cur_props: Dict[str, str] = {}

    def flush_node() -> None:
        if cur_id is None:
            return
        haystack = " ".join(
            [
                cur_props.get("node.name", ""),
                cur_props.get("node.description", ""),
                cur_props.get("application.name", ""),
                cur_props.get("media.name", ""),
                cur_props.get("media.class", ""),
            ]
        ).lower()
        proc_match = cur_props.get("application.process.id", "") == str(pid)
        kw_match = any(k in haystack for k in ("ratrix", "screencast", "xdg"))
        if proc_match or kw_match:
            name = (
                cur_props.get("node.name")
                or cur_props.get("node.description")
                or cur_props.get("application.name")
                or f"node-{cur_id}"
            )
            mclass = cur_props.get("media.class", "")
            label = f"{name} ({mclass})" if mclass else name
            matches.append(label)

    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("id "):
            flush_node()
            cur_id = line.split(",", 1)[0].replace("id ", "").strip()
            cur_props = {}
        elif "=" in line and cur_id is not None:
            k, v = line.split("=", 1)
            cur_props[k.strip()] = v.strip().strip('"')

    flush_node()
    return matches


def _to_float_opt(tok: str) -> Optional[float]:
    tok = tok.strip()
    if not tok or tok in ("-", "N/A", "[N/A]", "Not Supported"):
        return None
    try:
        return float(tok)
    except ValueError:
        return None


def parse_nvidia_pmon(text: str, pid: int) -> Tuple[Optional[float], Optional[float], Optional[float], Optional[float]]:
    """Parse `nvidia-smi pmon -c 1 -s um` output.

    Returns (pid_vram_mb, gpu_sm_pct, gpu_enc_pct, gpu_dec_pct).
    """
    pid_vram: Optional[float] = None
    max_sm: Optional[float] = None
    max_enc: Optional[float] = None
    max_dec: Optional[float] = None
    saw_row = False

    for line in text.splitlines():
        s = line.strip()
        if not s or s.startswith("#"):
            continue
        cols = s.split()
        if len(cols) < 10:
            continue
        saw_row = True
        row_pid = cols[1]
        sm = _to_float_opt(cols[3])
        enc = _to_float_opt(cols[5])
        dec = _to_float_opt(cols[6])
        fb = _to_float_opt(cols[9])

        if sm is not None:
            max_sm = sm if max_sm is None else max(max_sm, sm)
        if enc is not None:
            max_enc = enc if max_enc is None else max(max_enc, enc)
        if dec is not None:
            max_dec = dec if max_dec is None else max(max_dec, dec)

        if row_pid.isdigit() and int(row_pid) == pid and fb is not None:
            pid_vram = (pid_vram or 0.0) + fb

    if saw_row and pid_vram is None:
        pid_vram = 0.0
    return (pid_vram, max_sm, max_enc, max_dec)


class ProcMonitor:
    """Samples Linux /proc, optional nvidia-smi, and optional PipeWire nodes for a PID."""

    def __init__(self, pid: int, start_monotonic: float, target_exe: str) -> None:
        self.pid = pid
        self.start_monotonic = start_monotonic
        self.target_exe = target_exe

        self.prev_sample_time: Optional[float] = None
        self.prev_proc_ticks: Optional[int] = None
        self.prev_thread_ticks: Dict[int, int] = {}
        self.prev_io_read_bytes: Optional[int] = None
        self.prev_io_write_bytes: Optional[int] = None

        self.has_nvidia_smi = shutil.which("nvidia-smi") is not None
        self.nvidia_pmon_supported = self.has_nvidia_smi
        self.has_pw_cli = shutil.which("pw-cli") is not None
        self.pw_available = self.has_pw_cli
        self.last_pw_poll: float = 0.0
        self.last_pw_nodes: Optional[int] = None
        self.last_pw_names: List[str] = []

        self.gpu_info = self._probe_gpu_info() if self.has_nvidia_smi else "Not detected"

    def _probe_gpu_info(self) -> str:
        try:
            res = subprocess.run(
                [
                    "nvidia-smi",
                    "--query-gpu=name,memory.total,driver_version",
                    "--format=csv,noheader,nounits",
                ],
                capture_output=True,
                text=True,
                timeout=2.0,
            )
            if res.returncode == 0 and res.stdout.strip():
                lines = [ln.strip() for ln in res.stdout.strip().splitlines() if ln.strip()]
                formatted = []
                for ln in lines:
                    parts = [p.strip() for p in ln.split(",")]
                    if len(parts) >= 3:
                        formatted.append(f"{parts[0]} ({parts[1]} MB VRAM, driver {parts[2]})")
                    else:
                        formatted.append(ln)
                return "; ".join(formatted)
        except (OSError, subprocess.SubprocessError):
            pass
        return "nvidia-smi unavailable"

    def _read_proc_file(self, rel: str) -> Optional[str]:
        try:
            with open(f"/proc/{self.pid}/{rel}", "r", encoding="utf-8", errors="replace") as f:
                return f.read()
        except OSError:
            return None

    def _sample_gpu(self) -> Tuple[Optional[float], Optional[float], Optional[float], Optional[float]]:
        if not self.has_nvidia_smi:
            return (None, None, None, None)

        vram_mb: Optional[float] = None
        gpu_util: Optional[float] = None
        enc_util: Optional[float] = None
        dec_util: Optional[float] = None

        if self.nvidia_pmon_supported:
            try:
                res = subprocess.run(
                    ["nvidia-smi", "pmon", "-c", "1", "-s", "um"],
                    capture_output=True,
                    text=True,
                    timeout=1.5,
                )
                if res.returncode == 0:
                    vram_mb, gpu_util, enc_util, dec_util = parse_nvidia_pmon(res.stdout, self.pid)
                else:
                    self.nvidia_pmon_supported = False
            except (OSError, subprocess.SubprocessError):
                self.nvidia_pmon_supported = False

        # If pmon had '-' rows (idle GPU) or isn't supported, query overall GPU util & compute apps
        if gpu_util is None:
            try:
                res = subprocess.run(
                    [
                        "nvidia-smi",
                        "--query-gpu=utilization.gpu,utilization.encoder,utilization.decoder",
                        "--format=csv,noheader,nounits",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=1.5,
                )
                if res.returncode == 0 and res.stdout.strip():
                    parts = [p.strip() for p in res.stdout.strip().splitlines()[0].split(",")]
                    if len(parts) >= 3:
                        gpu_util = _to_float_opt(parts[0])
                        enc_util = _to_float_opt(parts[1])
                        dec_util = _to_float_opt(parts[2])
            except (OSError, subprocess.SubprocessError):
                pass

        if vram_mb is None:
            try:
                res = subprocess.run(
                    [
                        "nvidia-smi",
                        "--query-compute-apps=pid,used_memory",
                        "--format=csv,noheader,nounits",
                    ],
                    capture_output=True,
                    text=True,
                    timeout=1.5,
                )
                if res.returncode == 0:
                    total = 0.0
                    for ln in res.stdout.splitlines():
                        parts = [p.strip() for p in ln.split(",")]
                        if len(parts) >= 2 and parts[0].isdigit() and int(parts[0]) == self.pid:
                            val = _to_float_opt(parts[1])
                            if val is not None:
                                total += val
                    vram_mb = total
            except (OSError, subprocess.SubprocessError):
                pass

        return (vram_mb, gpu_util, enc_util, dec_util)

    def sample_pipewire(self, now_mono: float, force: bool = False) -> Tuple[Optional[int], List[str]]:
        if not self.pw_available:
            return (None, [])
        if not force and self.last_pw_poll > 0.0 and (now_mono - self.last_pw_poll) < 2.0:
            return (self.last_pw_nodes, list(self.last_pw_names))

        self.last_pw_poll = now_mono
        try:
            res = subprocess.run(
                ["pw-cli", "ls", "Node"],
                capture_output=True,
                text=True,
                timeout=1.5,
            )
            if res.returncode == 0:
                names = parse_pw_cli_nodes(res.stdout, self.pid)
                self.last_pw_nodes = len(names)
                self.last_pw_names = names
                return (self.last_pw_nodes, list(names))
            else:
                # Daemon unavailable / headless sandbox: disable further polling cleanly
                self.pw_available = False
                self.last_pw_nodes = None
                self.last_pw_names = []
        except (OSError, subprocess.SubprocessError):
            self.pw_available = False
            self.last_pw_nodes = None
            self.last_pw_names = []
        return (None, [])

    def capture_smaps(self, label: str, now_wall: Optional[float] = None) -> Optional[SmapsSnapshot]:
        text = self._read_proc_file("smaps")
        if text is None:
            return None
        wall = now_wall if now_wall is not None else time.time()
        elapsed = max(0.0, time.monotonic() - self.start_monotonic)
        return parse_smaps(text, self.target_exe, label, wall, elapsed)

    def sample(self, marker: str, force_pw: bool = False) -> Optional[Sample]:
        now_wall = time.time()
        now_mono = time.monotonic()
        elapsed = max(0.0, now_mono - self.start_monotonic)

        stat_text = self._read_proc_file("stat")
        if stat_text is None:
            return None
        _, proc_ticks = parse_proc_stat_ticks(stat_text)

        smaps_rollup_text = self._read_proc_file("smaps_rollup")
        status_text = self._read_proc_file("status")
        if smaps_rollup_text is None and status_text is None:
            return None

        rollup = parse_smaps_rollup(smaps_rollup_text) if smaps_rollup_text else {}
        status = parse_status(status_text) if status_text else {}

        rss_kb = rollup.get("Rss", status.get("VmRSS", 0))
        pss_kb = rollup.get("Pss", 0)
        anon_kb = rollup.get("Anonymous", status.get("RssAnon", 0))
        priv_dirty_kb = rollup.get("Private_Dirty", 0)
        priv_clean_kb = rollup.get("Private_Clean", 0)
        shared_clean_kb = rollup.get("Shared_Clean", 0)
        swap_kb = rollup.get("Swap", 0)
        vm_hwm_kb = status.get("VmHWM", rss_kb)
        threads_count = status.get("Threads", 0)

        try:
            fds = len(os.listdir(f"/proc/{self.pid}/fd"))
        except OSError:
            fds = 0

        # Live CPU% and per-thread CPU%
        dt_wall = (now_mono - self.prev_sample_time) if self.prev_sample_time is not None else 0.0
        cpu_pct = 0.0
        if dt_wall > 0.0 and self.prev_proc_ticks is not None:
            delta_ticks = max(0, proc_ticks - self.prev_proc_ticks)
            cpu_pct = ((delta_ticks / float(CLK_TCK)) / dt_wall) * 100.0

        cur_thread_ticks: Dict[int, int] = {}
        thread_cpus: List[ThreadCpu] = []
        try:
            tids = os.listdir(f"/proc/{self.pid}/task")
        except OSError:
            tids = []

        if not threads_count and tids:
            threads_count = len(tids)

        for tid_str in tids:
            if not tid_str.isdigit():
                continue
            tid = int(tid_str)
            t_stat = self._read_proc_file(f"task/{tid}/stat")
            if t_stat is None:
                continue
            comm_stat, t_ticks = parse_proc_stat_ticks(t_stat)
            t_comm = self._read_proc_file(f"task/{tid}/comm")
            t_name = t_comm.strip() if t_comm is not None and t_comm.strip() else comm_stat
            cur_thread_ticks[tid] = t_ticks

            if dt_wall > 0.0 and self.prev_sample_time is not None:
                prev_t = self.prev_thread_ticks.get(tid, 0)
                d_t = max(0, t_ticks - prev_t)
                t_pct = ((d_t / float(CLK_TCK)) / dt_wall) * 100.0
                thread_cpus.append(ThreadCpu(tid=tid, name=t_name, cpu_pct=t_pct))

        thread_cpus.sort(key=lambda t: t.cpu_pct, reverse=True)
        top_threads = thread_cpus[:5]

        self.prev_sample_time = now_mono
        self.prev_proc_ticks = proc_ticks
        self.prev_thread_ticks = cur_thread_ticks

        # Disk I/O
        io_text = self._read_proc_file("io")
        io_data = parse_proc_io(io_text) if io_text else {}
        io_read = io_data.get("read_bytes")
        io_write = io_data.get("write_bytes")
        io_rchar = io_data.get("rchar")
        io_wchar = io_data.get("wchar")

        d_read = 0
        d_write = 0
        if io_read is not None and self.prev_io_read_bytes is not None:
            d_read = max(0, io_read - self.prev_io_read_bytes)
        if io_write is not None and self.prev_io_write_bytes is not None:
            d_write = max(0, io_write - self.prev_io_write_bytes)
        if io_read is not None:
            self.prev_io_read_bytes = io_read
        if io_write is not None:
            self.prev_io_write_bytes = io_write

        # GPU & PipeWire
        vram_mb, gpu_util, enc_util, dec_util = self._sample_gpu()
        pw_nodes, pw_names = self.sample_pipewire(now_mono, force=force_pw)

        return Sample(
            timestamp=now_wall,
            elapsed_s=elapsed,
            marker=marker,
            rss_kb=rss_kb,
            pss_kb=pss_kb,
            anonymous_kb=anon_kb,
            private_dirty_kb=priv_dirty_kb,
            private_clean_kb=priv_clean_kb,
            shared_clean_kb=shared_clean_kb,
            swap_kb=swap_kb,
            vm_hwm_kb=vm_hwm_kb,
            threads=threads_count,
            fds=fds,
            cpu_pct=cpu_pct,
            top_threads=top_threads,
            io_read_bytes=io_read,
            io_write_bytes=io_write,
            io_rchar=io_rchar,
            io_wchar=io_wchar,
            io_delta_read_bytes=d_read,
            io_delta_write_bytes=d_write,
            vram_mb=vram_mb,
            gpu_util_pct=gpu_util,
            gpu_enc_pct=enc_util,
            gpu_dec_pct=dec_util,
            pw_nodes=pw_nodes,
            pw_node_names=pw_names,
        )


def get_system_env_info() -> Dict[str, str]:
    """Gather CPU model, core count, and total RAM from /proc."""
    cpu_model = "Unknown"
    try:
        with open("/proc/cpuinfo", "r", encoding="utf-8", errors="replace") as f:
            for ln in f:
                if ln.lower().startswith("model name"):
                    cpu_model = ln.split(":", 1)[1].strip()
                    break
    except OSError:
        pass

    ram_mb = "Unknown"
    try:
        with open("/proc/meminfo", "r", encoding="utf-8", errors="replace") as f:
            for ln in f:
                if ln.startswith("MemTotal:"):
                    parts = ln.split(":", 1)[1].strip().split()
                    if parts and parts[0].isdigit():
                        ram_mb = f"{int(parts[0]) / 1024.0:.0f} MB ({int(parts[0]) / (1024.0 * 1024.0):.1f} GB)"
                    break
    except OSError:
        pass

    return {
        "cpu": f"{cpu_model} ({os.cpu_count() or '?'} logical CPUs)",
        "ram": ram_mb,
    }


def _mb(kb: int) -> str:
    return f"{kb / 1024.0:.2f}"


def _opt_num(val: Optional[float], fmt: str = ".1f", default: str = "N/A") -> str:
    if val is None:
        return default
    return format(val, fmt)


def _opt_int(val: Optional[int], default: str = "N/A") -> str:
    if val is None:
        return default
    return str(val)


def write_metrics_csv(path: Path, samples: List[Sample]) -> None:
    """Write full time-series telemetry to metrics.csv."""
    headers = [
        "timestamp_iso",
        "elapsed_s",
        "marker",
        "rss_kb",
        "pss_kb",
        "anonymous_kb",
        "private_dirty_kb",
        "private_clean_kb",
        "shared_clean_kb",
        "swap_kb",
        "vm_hwm_kb",
        "threads",
        "fds",
        "cpu_pct",
        "top_threads",
        "io_read_bytes",
        "io_write_bytes",
        "io_rchar",
        "io_wchar",
        "io_delta_read_bytes",
        "io_delta_write_bytes",
        "vram_mb",
        "gpu_util_pct",
        "gpu_enc_pct",
        "gpu_dec_pct",
        "pw_nodes",
    ]
    with open(path, "w", newline="", encoding="utf-8") as f:
        writer = csv.writer(f)
        writer.writerow(headers)
        for s in samples:
            top_thr_str = ";".join(
                f"{t.name}({t.tid}):{t.cpu_pct:.1f}%" for t in s.top_threads
            )
            writer.writerow(
                [
                    format_iso(s.timestamp),
                    f"{s.elapsed_s:.3f}",
                    s.marker,
                    s.rss_kb,
                    s.pss_kb,
                    s.anonymous_kb,
                    s.private_dirty_kb,
                    s.private_clean_kb,
                    s.shared_clean_kb,
                    s.swap_kb,
                    s.vm_hwm_kb,
                    s.threads,
                    s.fds,
                    f"{s.cpu_pct:.2f}",
                    top_thr_str,
                    "" if s.io_read_bytes is None else s.io_read_bytes,
                    "" if s.io_write_bytes is None else s.io_write_bytes,
                    "" if s.io_rchar is None else s.io_rchar,
                    "" if s.io_wchar is None else s.io_wchar,
                    s.io_delta_read_bytes,
                    s.io_delta_write_bytes,
                    "" if s.vram_mb is None else f"{s.vram_mb:.1f}",
                    "" if s.gpu_util_pct is None else f"{s.gpu_util_pct:.1f}",
                    "" if s.gpu_enc_pct is None else f"{s.gpu_enc_pct:.1f}",
                    "" if s.gpu_dec_pct is None else f"{s.gpu_dec_pct:.1f}",
                    "" if s.pw_nodes is None else s.pw_nodes,
                ]
            )


def _pick_snapshot(
    snapshots: List[SmapsSnapshot],
    preferred_labels: Tuple[str, ...],
    fallback: Optional[SmapsSnapshot] = None,
) -> Optional[SmapsSnapshot]:
    for lbl in preferred_labels:
        for snap in snapshots:
            if snap.label == lbl:
                return snap
    return fallback


def _aggregate_phase_threads(
    samples: List[Sample],
    start_elapsed: float,
    end_elapsed: float,
) -> List[Tuple[str, float, float]]:
    """Return top threads [(name, max_cpu_pct, avg_cpu_pct)] inside [start, end]."""
    by_name: Dict[str, List[float]] = {}
    for s in samples:
        if start_elapsed <= s.elapsed_s <= end_elapsed:
            for t in s.top_threads:
                by_name.setdefault(t.name, []).append(t.cpu_pct)
    ranked = [
        (name, max(vals), sum(vals) / len(vals))
        for name, vals in by_name.items()
        if max(vals) > 0.0
    ]
    ranked.sort(key=lambda x: (x[1], x[2]), reverse=True)
    return ranked[:5]


def _phase_process_cpu_stats(
    samples: List[Sample],
    start_elapsed: float,
    end_elapsed: float,
) -> Optional[Tuple[float, float]]:
    """Return (mean_cpu_pct, median_cpu_pct) for samples inside [start, end]."""
    vals = [s.cpu_pct for s in samples if start_elapsed <= s.elapsed_s <= end_elapsed]
    if not vals:
        return None
    return (statistics.mean(vals), statistics.median(vals))


def write_report_md(
    path: Path,
    *,
    cmd_display: str,
    store_dir: str,
    rust_log: str,
    interval_ms: int,
    duration_s: float,
    exit_code: Optional[int],
    gpu_info: str,
    pw_available: bool,
    samples: List[Sample],
    events: List[EventRecord],
    snapshots: List[SmapsSnapshot],
    peak_snapshot: Optional[SmapsSnapshot],
    warnings: List[Tuple[float, float, str]],
) -> None:
    """Generate concise, self-contained Markdown performance report."""
    env = get_system_env_info()
    peak_hwm_kb = max((s.vm_hwm_kb for s in samples), default=0)
    peak_rss_kb = max((s.rss_kb for s in samples), default=0)
    peak_anon_kb = max((s.anonymous_kb for s in samples), default=0)
    final_rss_kb = samples[-1].rss_kb if samples else 0
    peak_threads = max((s.threads for s in samples), default=0)
    peak_fds = max((s.fds for s in samples), default=0)

    vram_vals = [s.vram_mb for s in samples if s.vram_mb is not None]
    peak_vram = f"{max(vram_vals):.1f} MB" if vram_vals else "N/A"
    pw_vals = [s.pw_nodes for s in samples if s.pw_nodes is not None]
    peak_pw = str(max(pw_vals)) if pw_vals else ("0 (unavailable)" if not pw_available else "0")

    last_read = next((s.io_read_bytes for s in reversed(samples) if s.io_read_bytes is not None), None)
    last_write = next((s.io_write_bytes for s in reversed(samples) if s.io_write_bytes is not None), None)
    last_rchar = next((s.io_rchar for s in reversed(samples) if s.io_rchar is not None), None)
    last_wchar = next((s.io_wchar for s in reversed(samples) if s.io_wchar is not None), None)

    lines: List[str] = []
    lines.append("# Ratrix Linux Performance & Action-Correlation Report")
    lines.append("")
    lines.append("## 1. Environment & Run Summary")
    lines.append("")
    lines.append(f"- **Command:** `{cmd_display}`")
    lines.append(f"- **RATRIX_STORE_DIR:** `{store_dir}`")
    lines.append(f"- **RUST_LOG:** `{rust_log}`")
    lines.append(f"- **Sample Interval:** `{interval_ms} ms` ({len(samples)} samples collected)")
    lines.append(f"- **Duration / Exit Code:** `{duration_s:.2f} s` (exit: `{exit_code}`)")
    lines.append(f"- **CPU:** {env['cpu']}")
    lines.append(f"- **System RAM:** {env['ram']}")
    lines.append(f"- **GPU:** {gpu_info}")
    lines.append(f"- **PipeWire (`pw-cli`):** {'Connected' if pw_available else 'Unavailable / Headless'}")
    lines.append(
        f"- **Memory Peaks:** VmHWM `{_mb(peak_hwm_kb)} MB` | Peak RSS `{_mb(peak_rss_kb)} MB` | "
        f"Peak Anon `{_mb(peak_anon_kb)} MB` | Final RSS `{_mb(final_rss_kb)} MB`"
    )
    lines.append(f"- **Peak VRAM / Threads / FDs / PW Nodes:** `{peak_vram}` / `{peak_threads}` / `{peak_fds}` / `{peak_pw}`")
    if last_read is not None and last_write is not None:
        lines.append(
            f"- **Total Disk I/O:** read_bytes `{last_read / 1024.0:.1f} KB`, "
            f"write_bytes `{last_write / 1024.0:.1f} KB` "
            f"(rchar `{(last_rchar or 0) / 1024.0:.1f} KB`, wchar `{(last_wchar or 0) / 1024.0:.1f} KB`)"
        )
    else:
        lines.append("- **Total Disk I/O:** `N/A`")
    lines.append("")

    # 2. Phase-by-Phase Delta Table
    lines.append("## 2. Phase-by-Phase Delta Table")
    lines.append("")
    lines.append(
        "| Time | Elapsed | Marker / Event | RSS MB | PSS MB | ΔRSS MB | Anon Heap MB | VRAM MB | Live CPU% | Threads | FDs | PW Nodes | Disk R/W KB |"
    )
    lines.append("|---|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|---:|")

    phase_events = [e for e in events if e.kind in ("auto", "interactive", "lifecycle") and e.sample is not None]
    prev_rss_kb: Optional[int] = None
    for ev in phase_events:
        s = ev.sample
        assert s is not None
        delta_str = "0.00" if prev_rss_kb is None else f"{(s.rss_kb - prev_rss_kb) / 1024.0:+.2f}"
        prev_rss_kb = s.rss_kb
        anon_mb = _mb(
            ev.snapshot.buckets["Heap / Anonymous Arenas"].rss_kb
            if ev.snapshot is not None
            else s.anonymous_kb
        )
        rw_kb = (
            f"{s.io_read_bytes / 1024.0:.0f}/{s.io_write_bytes / 1024.0:.0f}"
            if s.io_read_bytes is not None and s.io_write_bytes is not None
            else "N/A"
        )
        lines.append(
            f"| {format_ts(ev.timestamp).split()[1]} | {ev.elapsed_s:.2f}s | `{ev.label}` | "
            f"{_mb(s.rss_kb)} | {_mb(s.pss_kb)} | {delta_str} | {anon_mb} | {_opt_num(s.vram_mb)} | "
            f"{s.cpu_pct:.1f}% | {s.threads} | {s.fds} | {_opt_int(s.pw_nodes)} | {rw_kb} |"
        )
    if not phase_events:
        lines.append("| - | - | *(no phase markers recorded)* | - | - | - | - | - | - | - | - | - | - |")
    lines.append("")

    # 3. Memory Composition Comparison (smaps Buckets)
    lines.append("## 3. Memory Composition Comparison (`smaps` Buckets)")
    lines.append("")
    idle_snap = _pick_snapshot(
        snapshots,
        ("idle_chat", "sync_start", "app_launch", "baseline"),
        snapshots[0] if snapshots else None,
    )
    after_stop_snap = _pick_snapshot(
        snapshots,
        ("screenshare_teardown_done", "share_stopped", "portal_closed", "screenshare_stop_ui"),
    )
    post_call_snap = _pick_snapshot(
        snapshots,
        ("post_call_idle", "call_left", "shutdown", "final"),
        snapshots[-1] if snapshots else None,
    )
    cols: List[Tuple[str, Optional[SmapsSnapshot]]] = [
        ("Idle / Baseline", idle_snap),
        ("Peak RSS", peak_snapshot),
        ("After Share Stop", after_stop_snap),
        ("Post-Call / Final", post_call_snap),
    ]

    header_row = "| Bucket (RSS MB / PrivDirty MB) | " + " | ".join(
        f"{title} ({snap.label if snap else 'N/A'})" for title, snap in cols
    ) + " |"
    sep_row = "|---|" + "|".join("---:" for _ in cols) + "|"
    lines.append(header_row)
    lines.append(sep_row)

    for bname in BUCKET_ORDER:
        cells = []
        for _, snap in cols:
            if snap is None:
                cells.append("N/A")
            else:
                st = snap.buckets[bname]
                cells.append(f"{_mb(st.rss_kb)} / {_mb(st.private_dirty_kb)}")
        lines.append(f"| {bname} | " + " | ".join(cells) + " |")

    total_cells = []
    for _, snap in cols:
        if snap is None:
            total_cells.append("N/A")
        else:
            total_cells.append(f"**{_mb(snap.total_rss_kb)} / {_mb(snap.total_priv_dirty_kb)}**")
    lines.append("| **Total** | " + " | ".join(total_cells) + " |")
    lines.append("")

    def append_top_mappings(title: str, snap: Optional[SmapsSnapshot]) -> None:
        lines.append(f"### {title}")
        lines.append("")
        if snap is None or not snap.top_mappings:
            lines.append("*(No `smaps` snapshot available)*")
            lines.append("")
            return
        lines.append(f"Snapshot `{snap.label}` at `{snap.elapsed_s:.2f}s` (Total RSS `{_mb(snap.total_rss_kb)} MB`):")
        lines.append("")
        lines.append("| # | RSS MB | Anon MB | PrivDirty MB | Perms | Bucket | Mapping |")
        lines.append("|---:|---:|---:|---:|---|---|---|")
        for idx, m in enumerate(snap.top_mappings[:12], 1):
            lines.append(
                f"| {idx} | {_mb(m.rss_kb)} | {_mb(m.anonymous_kb)} | {_mb(m.private_dirty_kb)} | "
                f"`{m.perms}` | {m.bucket} | `{m.pathname}` ({m.addr}) |"
            )
        lines.append("")

    append_top_mappings("Top 12 Individual Mappings at Peak RSS", peak_snapshot)
    append_top_mappings(
        "Top 12 Individual Mappings at Post-Stop / Final",
        after_stop_snap or post_call_snap,
    )

    # 4. Top CPU Threads by Phase
    lines.append("## 4. Top CPU Threads by Phase")
    lines.append("")

    def find_ev_time(labels: Tuple[str, ...]) -> Optional[float]:
        for lbl in labels:
            for ev in events:
                if ev.label == lbl:
                    return ev.elapsed_s
        return None

    t_start = samples[0].elapsed_s if samples else 0.0
    t_end = samples[-1].elapsed_s if samples else duration_s
    t_call = find_ev_time(("call_join", "voice_joined"))
    t_share = find_ev_time(("screenshare_start", "share_active"))
    t_stop = find_ev_time(("screenshare_stop_ui", "screenshare_teardown_done", "share_stopped", "portal_closed"))

    phase_windows: List[Tuple[str, float, float]] = []
    idle_end = t_call or t_share or t_stop or t_end
    phase_windows.append(("Idle / Startup", t_start, idle_end))
    if t_call is not None:
        voice_end = t_share or t_stop or t_end
        if voice_end >= t_call:
            phase_windows.append(("Voice Call", t_call, voice_end))
    if t_share is not None:
        share_end = t_stop or t_end
        if share_end >= t_share:
            t_preview_toggle = next(
                (
                    ev.elapsed_s
                    for ev in events
                    if ev.label == "preview_toggled" and t_share <= ev.elapsed_s <= share_end
                ),
                None,
            )
            if t_preview_toggle is not None:
                phase_windows.append(("Active Screenshare (Preview ON)", t_share, t_preview_toggle))
                phase_windows.append(("Active Screenshare (Preview HIDDEN)", t_preview_toggle, share_end))
            else:
                phase_windows.append(("Active Screenshare (Preview ON)", t_share, share_end))
    if t_stop is not None:
        phase_windows.append(("Post-Stop / Shutdown", t_stop, t_end))

    for pname, w0, w1 in phase_windows:
        ranked = _aggregate_phase_threads(samples, w0, w1)
        cpu_stats = _phase_process_cpu_stats(samples, w0, w1)
        cpu_summary = (
            f"proc CPU mean `{cpu_stats[0]:.1f}%` / median `{cpu_stats[1]:.1f}%`"
            if cpu_stats is not None
            else "proc CPU `N/A`"
        )
        lines.append(f"- **{pname} (`{w0:.2f}s`–`{w1:.2f}s`, {cpu_summary}):**")
        if not ranked:
            lines.append("  - *(No active thread CPU delta observed in this window)*")
        else:
            for tname, max_pct, avg_pct in ranked:
                lines.append(f"  - `{tname}` — peak `{max_pct:.1f}%`, avg `{avg_pct:.1f}%`")
    lines.append("")

    # 5. Lifecycle & Anomaly Timeline
    lines.append("## 5. Lifecycle & Anomaly Timeline")
    lines.append("")
    for ev in events:
        t_str = format_ts(ev.timestamp).split()[1]
        lines.append(f"- `{t_str}` (`+{ev.elapsed_s:.2f}s`) **[{ev.kind}] `{ev.label}`**: {ev.detail}")

    # Teardown latency calculations
    t_stop_ui = find_ev_time(("screenshare_stop_ui",))
    t_td_done = find_ev_time(("screenshare_teardown_done",))
    t_portal = find_ev_time(("portal_closed",))
    if t_stop_ui is not None and t_td_done is not None:
        lines.append(
            f"- **Teardown Timing:** `UI Stop Share` → `StopScreenshare teardown completed` = "
            f"`{max(0.0, (t_td_done - t_stop_ui) * 1000.0):.0f} ms`"
        )
    if t_stop_ui is not None and t_portal is not None:
        lines.append(
            f"- **Portal Close Timing:** `UI Stop Share` → `portal session.close()` = "
            f"`{max(0.0, (t_portal - t_stop_ui) * 1000.0):.0f} ms`"
        )

    # OpenH264 / encoder warnings
    if warnings:
        lines.append(f"- **Detected Encoder / Runtime Warnings ({len(warnings)}):**")
        for ts, el, msg in warnings[:20]:
            lines.append(f"  - `{format_ts(ts).split()[1]}` (`+{el:.2f}s`): `{msg}`")
        if len(warnings) > 20:
            lines.append(f"  - *(... {len(warnings) - 20} more warnings in `raw_redacted.log`)*")
    else:
        lines.append("- **Encoder / Runtime Warnings:** None detected")

    # Idle-to-Idle leak delta (pre-call idle -> post-call idle) & PipeWire nodes check
    if samples:
        pre_idle_s: Sample = samples[0]
        if t_call is not None:
            pre_candidates = [s for s in samples if s.elapsed_s < t_call]
            if pre_candidates:
                pre_idle_s = pre_candidates[-1]
        else:
            t_sync = find_ev_time(("sync_start",))
            if t_share is not None:
                pre_candidates = [s for s in samples if s.elapsed_s < t_share]
                if pre_candidates:
                    pre_idle_s = pre_candidates[-1]
            elif t_sync is not None:
                pre_candidates = [s for s in samples if s.elapsed_s >= t_sync]
                if pre_candidates:
                    pre_idle_s = pre_candidates[0]

        post_ev = next(
            (ev for ev in reversed(events) if ev.label == "call_left"),
            None,
        ) or next(
            (ev for ev in reversed(events) if ev.label == "screenshare_teardown_done"),
            None,
        )
        post_idle_s: Sample = samples[-1]
        if post_ev is not None:
            t_shutdown = next(
                (ev.elapsed_s for ev in events if ev.label == "shutdown" and ev.elapsed_s >= post_ev.elapsed_s),
                None,
            )
            post_candidates = [
                s
                for s in samples
                if s.elapsed_s >= post_ev.elapsed_s
                and (t_shutdown is None or s.elapsed_s <= t_shutdown)
            ]
            if post_candidates:
                post_idle_s = post_candidates[-1]
            elif post_ev.sample is not None:
                post_idle_s = post_ev.sample

        def _fmt_opt_delta(a: Optional[float], b: Optional[float], fmt: str = "+.1f", suffix: str = "") -> str:
            if a is None or b is None:
                return "N/A"
            return f"{b - a:{fmt}}{suffix}"

        def _fmt_opt_int_delta(a: Optional[int], b: Optional[int]) -> str:
            if a is None or b is None:
                return "N/A"
            return f"{b - a:+d}"

        vram_delta = _fmt_opt_delta(pre_idle_s.vram_mb, post_idle_s.vram_mb, "+.1f", " MB")
        pw_delta = _fmt_opt_int_delta(pre_idle_s.pw_nodes, post_idle_s.pw_nodes)
        lines.append(
            f"- **Idle-to-Idle Delta (`pre-call idle` @ `{pre_idle_s.elapsed_s:.2f}s` → "
            f"`post-call idle` @ `{post_idle_s.elapsed_s:.2f}s`):**"
        )
        lines.append(
            f"  - `RSS MB`: `{_mb(pre_idle_s.rss_kb)}` → `{_mb(post_idle_s.rss_kb)}` "
            f"(`{(post_idle_s.rss_kb - pre_idle_s.rss_kb) / 1024.0:+.2f} MB`)"
        )
        lines.append(
            f"  - `PSS MB`: `{_mb(pre_idle_s.pss_kb)}` → `{_mb(post_idle_s.pss_kb)}` "
            f"(`{(post_idle_s.pss_kb - pre_idle_s.pss_kb) / 1024.0:+.2f} MB`)"
        )
        lines.append(
            f"  - `Anon MB`: `{_mb(pre_idle_s.anonymous_kb)}` → `{_mb(post_idle_s.anonymous_kb)}` "
            f"(`{(post_idle_s.anonymous_kb - pre_idle_s.anonymous_kb) / 1024.0:+.2f} MB`)"
        )
        lines.append(
            f"  - `VRAM MB`: `{_opt_num(pre_idle_s.vram_mb)}` → `{_opt_num(post_idle_s.vram_mb)}` (`{vram_delta}`)"
        )
        lines.append(
            f"  - `Threads`: `{pre_idle_s.threads}` → `{post_idle_s.threads}` (`{post_idle_s.threads - pre_idle_s.threads:+d}`)"
        )
        lines.append(
            f"  - `FDs`: `{pre_idle_s.fds}` → `{post_idle_s.fds}` (`{post_idle_s.fds - pre_idle_s.fds:+d}`)"
        )
        lines.append(
            f"  - `PW Nodes`: `{_opt_int(pre_idle_s.pw_nodes)}` → `{_opt_int(post_idle_s.pw_nodes)}` (`{pw_delta}`)"
        )
        final_s = samples[-1]
        if final_s.pw_nodes is not None:
            node_desc = ", ".join(final_s.pw_node_names) if final_s.pw_node_names else "none"
            lines.append(
                f"- **PipeWire Nodes Remaining at Final Sample:** `{final_s.pw_nodes}` ({node_desc})"
            )
    lines.append("")

    # 6. Multi-Cycle Leak Summary
    lines.append("## 6. Multi-Cycle Leak Summary")
    lines.append("")
    share_td_events = [
        ev for ev in events if ev.label == "screenshare_teardown_done" and ev.sample is not None
    ]
    call_left_events = [
        ev for ev in events if ev.label == "call_left" and ev.sample is not None
    ]
    cycle_events = (
        share_td_events
        if len(share_td_events) >= 2
        else (call_left_events if len(call_left_events) >= 2 else [])
    )
    if len(cycle_events) >= 2:
        lines.append(
            "| Cycle | Marker | Elapsed | RSS MB | PSS MB | Anon MB | VRAM MB | Threads | FDs | PW Nodes |"
        )
        lines.append("|---:|---|---:|---:|---:|---:|---:|---:|---:|---:|")
        for idx, ev in enumerate(cycle_events, 1):
            cs = ev.sample
            assert cs is not None
            lines.append(
                f"| {idx} | `{ev.label}` | {ev.elapsed_s:.2f}s | {_mb(cs.rss_kb)} | {_mb(cs.pss_kb)} | "
                f"{_mb(cs.anonymous_kb)} | {_opt_num(cs.vram_mb)} | {cs.threads} | {cs.fds} | {_opt_int(cs.pw_nodes)} |"
            )
        c1 = cycle_events[0].sample
        cn = cycle_events[-1].sample
        assert c1 is not None and cn is not None
        vram_c_delta = (
            f"{cn.vram_mb - c1.vram_mb:+.1f}"
            if c1.vram_mb is not None and cn.vram_mb is not None
            else "N/A"
        )
        pw_c_delta = (
            f"{cn.pw_nodes - c1.pw_nodes:+d}"
            if c1.pw_nodes is not None and cn.pw_nodes is not None
            else "N/A"
        )
        lines.append(
            f"| **Cycle 1 → {len(cycle_events)} Δ** | — | {cycle_events[-1].elapsed_s - cycle_events[0].elapsed_s:+.2f}s | "
            f"{(cn.rss_kb - c1.rss_kb) / 1024.0:+.2f} | {(cn.pss_kb - c1.pss_kb) / 1024.0:+.2f} | "
            f"{(cn.anonymous_kb - c1.anonymous_kb) / 1024.0:+.2f} | {vram_c_delta} | "
            f"{cn.threads - c1.threads:+d} | {cn.fds - c1.fds:+d} | {pw_c_delta} |"
        )
    else:
        lines.append(
            "- *(Only 1 cycle observed; running 2+ `Screenshare → Stop Share` cycles enables per-cycle leak verification.)*"
        )
    lines.append("")

    path.write_text("\n".join(lines), encoding="utf-8")


SELF_TEST_CHILD_CODE = r"""
import gc
import sys
import threading
import time

def burn_cpu(stop_evt):
    x = 0
    while not stop_evt.is_set():
        x = (x + 1) % 1000003

print("Launching foreground GPUI shell (Layout A default)", flush=True)
print("Homeserver advertises MSC4186; starting native Sliding Sync", flush=True)
print(
    'DEBUG ratrix_rtc: Authorization: Bearer super_secret_token_abc123 '
    'access_token="secret_at_xyz" jwt=eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig '
    'password=mysecret',
    flush=True,
)
time.sleep(0.45)

print("Sending POST /sfu/get", flush=True)
stop_evt = threading.Event()
t = threading.Thread(target=burn_cpu, args=(stop_evt,), name="rtc-self-test")
t.start()
time.sleep(0.35)

print("Publishing LiveKit screenshare video track", flush=True)
print("WARN ratrix_rtc::encoder: Falling back to OpenH264 software encoder", flush=True)

# Allocate and fault 48 MB of anonymous memory so smaps & VmHWM move noticeably
buf = bytearray(48 * 1024 * 1024)
for off in range(0, len(buf), 4096):
    buf[off] = 1
time.sleep(0.35)
print("UI local screenshare preview watching toggled watching=false", flush=True)
time.sleep(0.20)

print("UI Stop Share triggered", flush=True)
time.sleep(0.08)
stop_evt.set()
t.join(timeout=1.0)
del buf
gc.collect()
time.sleep(0.20)

print("StopScreenshare teardown completed", flush=True)
print("XDG ScreenCast portal session.close() completed", flush=True)
time.sleep(0.15)
print("LeaveCall teardown completed room_id=!self-test:localhost", flush=True)
time.sleep(0.15)
print("ratrix-core actor executing ShutdownActor", flush=True)
time.sleep(0.15)
"""


def parse_args(argv: Optional[List[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Zero-dependency Linux performance & action-correlation profiler for Ratrix"
    )
    parser.add_argument(
        "--bin",
        default="./target/release/ratrix",
        help="Path to ratrix binary (default: ./target/release/ratrix)",
    )
    parser.add_argument(
        "--store-dir",
        default="/tmp/ratrix-live",
        help="Value for RATRIX_STORE_DIR (default: /tmp/ratrix-live)",
    )
    parser.add_argument(
        "--rust-log",
        default="info,ratrix_rtc=debug,ratrix_media=debug,ratrix_ui=info",
        help="Value for RUST_LOG",
    )
    parser.add_argument(
        "--interval-ms",
        type=int,
        default=500,
        help="Telemetry polling interval in milliseconds (default: 500)",
    )
    parser.add_argument(
        "--out-dir",
        default=None,
        help="Output report directory (default: target/perf-reports/<YYYYMMDD_HHMMSS>)",
    )
    parser.add_argument(
        "--self-test",
        action="store_true",
        help="Run a ~2s headless self-test against a Python child subprocess",
    )
    return parser.parse_args(argv)


class TerminalController:
    """Non-blocking stdin marker reader supporting raw 1-8 hotkeys and custom lines."""

    def __init__(self) -> None:
        self.is_tty = sys.stdin.isatty() and termios is not None and tty is not None
        self.fd: Optional[int] = None
        self.orig_attrs = None
        self.closed = False
        self.buf = ""

        try:
            self.fd = sys.stdin.fileno()
        except Exception:
            self.closed = True
            return

        if self.is_tty and self.fd is not None:
            try:
                self.orig_attrs = termios.tcgetattr(self.fd)
                tty.setcbreak(self.fd)
            except Exception:
                self.orig_attrs = None
                self.is_tty = False

    def restore(self) -> None:
        if self.orig_attrs is not None and self.fd is not None and termios is not None:
            try:
                termios.tcsetattr(self.fd, termios.TCSADRAIN, self.orig_attrs)
            except Exception:
                pass
            self.orig_attrs = None

    def poll_markers(self) -> List[str]:
        if self.closed or self.fd is None:
            return []
        markers: List[str] = []
        try:
            rlist, _, _ = select.select([self.fd], [], [], 0.0)
        except (OSError, ValueError):
            self.closed = True
            return []
        if not rlist:
            return []

        try:
            chunk = os.read(self.fd, 256)
        except OSError:
            self.closed = True
            return []
        if not chunk:
            self.closed = True
            return []

        text = chunk.decode("utf-8", errors="replace")
        if self.is_tty:
            for ch in text:
                if not self.buf and ch in INTERACTIVE_MARKERS:
                    markers.append(INTERACTIVE_MARKERS[ch])
                elif ch in ("\n", "\r"):
                    lbl = self.buf.strip()
                    self.buf = ""
                    if lbl:
                        markers.append(INTERACTIVE_MARKERS.get(lbl, lbl))
                elif ch in ("\x7f", "\x08"):
                    self.buf = self.buf[:-1]
                elif ch >= " ":
                    self.buf += ch
        else:
            self.buf += text
            while "\n" in self.buf:
                line, self.buf = self.buf.split("\n", 1)
                lbl = line.strip()
                if lbl:
                    markers.append(INTERACTIVE_MARKERS.get(lbl, lbl))
        return markers


def main(argv: Optional[List[str]] = None) -> int:
    args = parse_args(argv)
    if args.interval_ms < 50:
        print("Error: --interval-ms must be >= 50", file=sys.stderr)
        return 2

    stamp = dt.datetime.now().strftime("%Y%m%d_%H%M%S")
    out_dir = Path(args.out_dir) if args.out_dir else Path("target/perf-reports") / stamp
    out_dir.mkdir(parents=True, exist_ok=True)

    raw_log_path = out_dir / "raw_redacted.log"
    metrics_csv_path = out_dir / "metrics.csv"
    report_md_path = out_dir / "report.md"

    if args.self_test:
        cmd = [sys.executable, "-u", "-c", SELF_TEST_CHILD_CODE]
        cmd_display = f"{sys.executable} -u -c <self-test-workload>"
        target_exe = os.path.realpath(sys.executable)
    else:
        bin_path = Path(args.bin)
        if not bin_path.exists():
            print(f"Error: target binary not found: {bin_path}", file=sys.stderr)
            return 1
        cmd = [str(bin_path)]
        cmd_display = str(bin_path)
        target_exe = os.path.realpath(str(bin_path))

    env = os.environ.copy()
    env["RATRIX_STORE_DIR"] = args.store_dir
    env["RUST_LOG"] = args.rust_log

    is_stdout_tty = sys.stdout.isatty()
    print(f"[perf_profile] Output directory: {out_dir}")
    print(f"[perf_profile] Launching: {cmd_display}")
    if is_stdout_tty:
        print(
            "[perf_profile] Keys: 1=idle_chat 2=browse_scroll 3=voice_joined 4=share_active "
            "5=preview_hidden 6=share_stopped 7=call_left 8=post_call_idle | text+Enter=custom"
        )

    start_wall = time.time()
    start_mono = time.monotonic()
    proc = subprocess.Popen(
        cmd,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        env=env,
        bufsize=0,
    )

    log_q: queue.Queue[Optional[Tuple[float, float, str]]] = queue.Queue()

    def _log_reader() -> None:
        assert proc.stdout is not None
        buf = b""
        while True:
            chunk = proc.stdout.read(4096)
            if not chunk:
                break
            buf += chunk
            while b"\n" in buf:
                raw_ln, buf = buf.split(b"\n", 1)
                ts_w = time.time()
                ts_m = time.monotonic()
                txt = raw_ln.decode("utf-8", errors="replace").rstrip("\r")
                log_q.put((ts_w, ts_m, txt))
        if buf:
            log_q.put((time.time(), time.monotonic(), buf.decode("utf-8", errors="replace").rstrip("\r")))
        log_q.put(None)

    reader_thread = threading.Thread(target=_log_reader, daemon=True)
    reader_thread.start()

    monitor = ProcMonitor(proc.pid, start_mono, target_exe)
    term = TerminalController()

    samples: List[Sample] = []
    events: List[EventRecord] = []
    snapshots: List[SmapsSnapshot] = []
    warnings: List[Tuple[float, float, str]] = []
    peak_snapshot: Optional[SmapsSnapshot] = None
    peak_rss_for_smaps = 0

    current_marker = "startup"
    interval_s = args.interval_ms / 1000.0
    next_sample_mono = start_mono
    log_eof = False
    interrupted = False

    def handle_sigint(_signum: int, _frame: object) -> None:
        nonlocal interrupted
        interrupted = True
        if proc.poll() is None:
            try:
                proc.send_signal(signal.SIGINT)
            except OSError:
                pass

    prev_sigint = signal.signal(signal.SIGINT, handle_sigint)

    def print_status_line(s: Sample) -> None:
        if not is_stdout_tty:
            return
        vram_s = f"{s.vram_mb:.0f}M" if s.vram_mb is not None else "N/A"
        pw_s = str(s.pw_nodes) if s.pw_nodes is not None else "N/A"
        bar = (
            f"\r\033[K[+{s.elapsed_s:6.1f}s] RSS:{_mb(s.rss_kb)}MB "
            f"(HWM:{_mb(s.vm_hwm_kb)}MB) | CPU:{s.cpu_pct:5.1f}% | "
            f"VRAM:{vram_s} | Thr:{s.threads} | FD:{s.fds} | PW:{pw_s} | {s.marker}"
        )
        if term.buf:
            bar += f" | input> {term.buf}"
        sys.stdout.write(bar[:160])
        sys.stdout.flush()

    def print_notice(msg: str) -> None:
        if is_stdout_tty:
            sys.stdout.write(f"\r\033[K{msg}\n")
            sys.stdout.flush()
        else:
            print(msg, flush=True)

    def record_marker(
        kind: str, label: str, detail: str, ts_wall: float, ts_mono: Optional[float] = None
    ) -> None:
        nonlocal current_marker, peak_snapshot, peak_rss_for_smaps
        current_marker = label
        el = max(0.0, (ts_mono if ts_mono is not None else time.monotonic()) - start_mono)
        s = monitor.sample(marker=label, force_pw=True)
        snap = monitor.capture_smaps(label=label, now_wall=ts_wall)
        if s is not None:
            samples.append(s)
        if snap is not None:
            snapshots.append(snap)
            if snap.total_rss_kb >= peak_rss_for_smaps:
                peak_rss_for_smaps = snap.total_rss_kb
                peak_snapshot = snap
        events.append(
            EventRecord(
                timestamp=ts_wall,
                elapsed_s=el,
                kind=kind,
                label=label,
                detail=detail,
                sample=s,
                snapshot=snap,
            )
        )
        rss_str = f"{_mb(s.rss_kb)} MB" if s else "exited"
        print_notice(f"[marker +{el:6.2f}s] {kind}:{label} (RSS {rss_str}) - {detail}")

    try:
        with open(raw_log_path, "w", encoding="utf-8") as log_file:
            # Capture initial baseline sample + smaps
            base_s = monitor.sample(marker="baseline", force_pw=True)
            base_snap = monitor.capture_smaps(label="baseline", now_wall=start_wall)
            if base_s is not None:
                samples.append(base_s)
            if base_snap is not None:
                snapshots.append(base_snap)
                peak_rss_for_smaps = base_snap.total_rss_kb
                peak_snapshot = base_snap
            events.append(
                EventRecord(
                    timestamp=start_wall,
                    elapsed_s=0.0,
                    kind="lifecycle",
                    label="baseline",
                    detail="Profiler attached to target process",
                    sample=base_s,
                    snapshot=base_snap,
                )
            )

            while True:
                # Drain log queue
                while True:
                    try:
                        item = log_q.get_nowait()
                    except queue.Empty:
                        break
                    if item is None:
                        log_eof = True
                        break
                    ts_line, ts_mono, raw_line = item
                    redacted = redact_log_line(raw_line)
                    log_file.write(f"[{format_ts(ts_line)}] {redacted}\n")
                    log_file.flush()

                    clean = strip_ansi(redacted)
                    lower_clean = clean.lower()

                    if "openh264" in lower_clean or "software fallback" in lower_clean:
                        warnings.append(
                            (ts_line, max(0.0, ts_mono - start_mono), clean[:200])
                        )
                    elif (
                        "session.close() failed" in lower_clean
                        or "timed out waiting for xdg screencast" in lower_clean
                        or "screenshare capture ended externally" in lower_clean
                    ):
                        warnings.append(
                            (ts_line, max(0.0, ts_mono - start_mono), clean[:200])
                        )

                    for substr, ev_label in AUTO_LOG_MARKERS:
                        if substr in clean:
                            record_marker("auto", ev_label, clean[:140], ts_line, ts_mono)
                            break

                # Poll interactive stdin markers
                for m_label in term.poll_markers():
                    record_marker(
                        "interactive",
                        m_label,
                        f"User terminal marker '{m_label}'",
                        time.time(),
                    )

                now_mono = time.monotonic()
                if now_mono >= next_sample_mono:
                    next_sample_mono = now_mono + interval_s
                    s = monitor.sample(marker=current_marker)
                    if s is not None:
                        samples.append(s)
                        print_status_line(s)
                        # Refresh peak smaps if RSS grew noticeably (>= 2 MB or >= 2%)
                        if (
                            s.rss_kb > peak_rss_for_smaps + 2048
                            or s.rss_kb > peak_rss_for_smaps * 1.02
                        ):
                            snap = monitor.capture_smaps(label="peak_rss", now_wall=s.timestamp)
                            if snap is not None and snap.total_rss_kb >= peak_rss_for_smaps:
                                peak_rss_for_smaps = snap.total_rss_kb
                                peak_snapshot = snap

                if proc.poll() is not None and log_eof:
                    break

                if interrupted and proc.poll() is None:
                    # Wait briefly after SIGINT before SIGTERM
                    if (time.monotonic() - start_mono) > 0:
                        pass

                time.sleep(0.03)
    finally:
        signal.signal(signal.SIGINT, prev_sigint)
        term.restore()
        if is_stdout_tty:
            sys.stdout.write("\r\033[K")
            sys.stdout.flush()

    exit_code = proc.poll()
    if exit_code is None:
        exit_code = proc.wait(timeout=5.0)
    duration_s = max(0.0, time.monotonic() - start_mono)

    write_metrics_csv(metrics_csv_path, samples)
    write_report_md(
        report_md_path,
        cmd_display=cmd_display,
        store_dir=args.store_dir,
        rust_log=args.rust_log,
        interval_ms=args.interval_ms,
        duration_s=duration_s,
        exit_code=exit_code,
        gpu_info=monitor.gpu_info,
        pw_available=monitor.pw_available,
        samples=samples,
        events=events,
        snapshots=snapshots,
        peak_snapshot=peak_snapshot,
        warnings=warnings,
    )

    print(f"[perf_profile] Done in {duration_s:.2f}s (exit={exit_code}, samples={len(samples)})")
    print(f"[perf_profile] Report:  {report_md_path}")
    print(f"[perf_profile] Metrics: {metrics_csv_path}")
    print(f"[perf_profile] Logs:    {raw_log_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
