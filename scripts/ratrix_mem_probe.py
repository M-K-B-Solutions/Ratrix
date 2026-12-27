#!/usr/bin/env python3
"""Linux memory/resource profiler for Ratrix (stdlib only)."""

from __future__ import annotations

import argparse
import datetime as dt
import json
import os
import re
import subprocess
import sys
import time
from collections import Counter
from pathlib import Path
from typing import Any, Callable, Dict, List, Optional, Sequence, Tuple


# --- implementation -------------------------------------------------------

ROLLUP_KEYS = (
    "Rss", "Pss", "Private_Dirty", "Private_Clean",
    "Shared_Dirty", "Shared_Clean", "Anonymous", "Swap",
)
STATUS_KEYS = ("VmRSS", "VmSize", "VmSwap", "Threads")
MAP_KEYS = ("Rss", "Pss", "Private_Dirty")
BUCKETS = (
    "heap", "anon", "stack", "memfd_shm",
    "gpu_drm", "shared_libs", "sqlite_db", "binary_other",
)
DIRTY_SUB_BUCKETS: Tuple[Tuple[str, str], ...] = (
    ("gpu_drm", "gpu_drm_dirty_mb"),
    ("memfd_shm", "memfd_shm_dirty_mb"),
    ("shared_libs", "shared_lib_dirty_mb"),
    ("stack", "stack_dirty_mb"),
    ("binary_other", "binary_other_dirty_mb"),
)


class ProbeError(RuntimeError):
    """User-facing failure; printed without a traceback."""


# --- pure parsers ---------------------------------------------------------


def _parse_kv_ints(text: str, keys: Sequence[str]) -> Dict[str, int]:
    out = {k: 0 for k in keys}
    for line in text.splitlines():
        key, sep, rest = line.partition(":")
        if sep and key in out:
            out[key] = int(rest.split()[0])
    return out


def parse_smaps_rollup(text: str) -> Dict[str, int]:
    return _parse_kv_ints(text, ROLLUP_KEYS)


def parse_status(text: str) -> Dict[str, int]:
    return _parse_kv_ints(text, STATUS_KEYS)


_MAP_HEADER = re.compile(r"^[0-9a-f]+-[0-9a-f]+ \S+ [0-9a-f]+ \S+ \d+ *(.*)$")


def parse_smaps(text: str) -> List[Dict[str, Any]]:
    maps: List[Dict[str, Any]] = []
    for line in text.splitlines():
        header = _MAP_HEADER.match(line)
        if header:
            maps.append({"path": header.group(1).strip(), **{k: 0 for k in MAP_KEYS}})
        elif maps:
            key, sep, rest = line.partition(":")
            if sep and key in MAP_KEYS:
                maps[-1][key] = int(rest.split()[0])
    return maps


def classify_mapping(path: str) -> str:
    bare = path.removesuffix(" (deleted)")
    if not bare or bare.startswith("[anon:"):
        return "anon"
    if bare == "[heap]":
        return "heap"
    if bare == "[stack]" or bare.startswith("[stack:"):
        return "stack"
    low = bare.lower()
    if bare.startswith(("/memfd:", "memfd:", "/dev/shm/", "anon_inode:dmabuf", "/dmabuf", "[anon_shmem:", "/SYSV")):
        return "memfd_shm"
    if bare.startswith("/run/user/") and ("wayland" in low or "pipewire" in low):
        return "memfd_shm"
    if bare.startswith(("/dev/nvidia", "/dev/dri/", "anon_inode:i915")):
        return "gpu_drm"
    name = low.rsplit("/", 1)[-1]
    if re.search(r"(\.db|\.sqlite[^/]*|-wal|-shm)$", name):
        return "sqlite_db"
    if re.search(r"\.so(\.[^/]*)?$", name):
        return "shared_libs"
    return "binary_other"


def summarize_mappings(
    maps: Sequence[Dict[str, Any]],
) -> Tuple[Dict[str, Dict[str, int]], List[Dict[str, Any]]]:
    """Return (per-bucket sums, top 10 pathnames by Pss with segments merged)."""
    buckets = {b: {k: 0 for k in MAP_KEYS} for b in BUCKETS}
    by_path: Dict[str, Dict[str, Any]] = {}
    for m in maps:
        path = m["path"] or "[anon]"
        merged = by_path.setdefault(path, {"path": path, **{k: 0 for k in MAP_KEYS}})
        bucket = buckets[classify_mapping(m["path"])]
        for k in MAP_KEYS:
            bucket[k] += m[k]
            merged[k] += m[k]
    top = sorted(by_path.values(), key=lambda m: (-m["Pss"], m["path"]))[:10]
    return buckets, top


def summarize_dirty_buckets_mb(
    buckets: Dict[str, Dict[str, int]],
) -> Dict[str, float]:
    """Return informational Private_Dirty sub-buckets in MiB from summarize_mappings()."""
    return {
        field: round(buckets.get(bucket, {}).get("Private_Dirty", 0) / 1024.0, 2)
        for bucket, field in DIRTY_SUB_BUCKETS
    }


def parse_stat(text: str) -> Tuple[int, int]:
    """Return (utime + stime, starttime) in clock ticks. comm may contain ')'."""
    fields = text.rsplit(")", 1)[1].split()
    return int(fields[11]) + int(fields[12]), int(fields[19])


def parse_uptime(text: str) -> float:
    return float(text.split()[0])


def cpu_percent(start: Tuple[int, float], end: Tuple[int, float], hz: int) -> Optional[float]:
    """CPU % between two (ticks, uptime) samples; 100 == one fully busy core."""
    elapsed = end[1] - start[1]
    if elapsed <= 0:
        return None
    return round((end[0] - start[0]) / hz / elapsed * 100, 2)


def group_threads(names: Sequence[str]) -> Dict[str, int]:
    counts = Counter(re.sub(r"[-_:#/ ]*\d+$", "", n) or n for n in names)
    return dict(sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])))


def classify_fd(target: str) -> str:
    if target.startswith("socket:"):
        return "socket"
    if target.startswith("pipe:"):
        return "pipe"
    if target.startswith(("anon_inode:", "/dmabuf")):
        return "anon_inode"
    if target.startswith(("/memfd:", "memfd:")):
        return "memfd"
    if target.startswith("/dev/") and not target.startswith("/dev/shm/"):
        return "device"
    return "file"


def select_pid(procs: Sequence[Dict[str, Any]], name: str, self_pid: int) -> int:
    matches = {}
    for p in procs:
        argv = p["argv"]
        if p["pid"] == self_pid or any(Path(a).name == "ratrix_mem_probe.py" for a in argv):
            continue
        argv0 = Path(argv[0]).name if argv else None
        if p["comm"] == name[:15] or argv0 == name:
            matches[p["pid"]] = p
    if not matches:
        raise ProbeError(f"no process matches --name {name!r}")
    parents = {p["pid"]: p["ppid"] for p in procs}

    def root_of(pid: int) -> int:
        root, cur, seen = pid, pid, set()
        while cur in parents and cur not in seen:
            seen.add(cur)
            if cur in matches:
                root = cur
            cur = parents[cur]
        return root

    roots = {root_of(pid) for pid in matches}
    if len(roots) == 1:
        return roots.pop()
    lines = [
        f"  {pid}  {' '.join(p['argv']) or '[' + p['comm'] + ']'}"
        for pid, p in sorted(matches.items())
    ]
    raise ProbeError(
        f"multiple unrelated processes match --name {name!r}; pass --pid with one of:\n"
        + "\n".join(lines)
    )


def _to_float(text: str) -> Optional[float]:
    try:
        return float(text.strip())
    except ValueError:
        return None


def parse_compute_apps(text: str) -> Dict[int, float]:
    out: Dict[int, float] = {}
    for line in text.splitlines():
        cols = [c.strip() for c in line.split(",")]
        if len(cols) == 2 and cols[0].isdigit():
            mib = _to_float(cols[1])
            if mib is not None:
                out[int(cols[0])] = out.get(int(cols[0]), 0.0) + mib
    return out


def parse_pmon(text: str) -> Dict[int, float]:
    out: Dict[int, float] = {}
    header: List[str] = []
    for line in text.splitlines():
        if line.startswith("#"):
            cols = line[1:].split()
            if "pid" in cols and "fb" in cols:
                header = cols
            continue
        cols = line.split()
        if not header or len(cols) <= header.index("fb"):
            continue
        pid, mib = cols[header.index("pid")], _to_float(cols[header.index("fb")])
        if pid.isdigit() and mib is not None:
            out[int(pid)] = out.get(int(pid), 0.0) + mib
    return out


def parse_query_pids(text: str) -> Dict[int, float]:
    out: Dict[int, float] = {}
    pid: Optional[int] = None
    for line in text.splitlines():
        key, _, value = (part.strip() for part in line.partition(":"))
        if key == "Process ID":
            pid = int(value) if value.isdigit() else None
        elif key == "Used GPU Memory" and pid is not None:
            match = re.fullmatch(r"(\d+(?:\.\d+)?) MiB", value)
            if match:
                out[pid] = out.get(pid, 0.0) + float(match.group(1))
            pid = None
    return out


def parse_gpu_used(text: str) -> Optional[float]:
    values = [v for v in map(_to_float, text.splitlines()) if v is not None]
    return sum(values) if values else None


# --- collection -----------------------------------------------------------


def _run_nvidia_smi(args: Sequence[str]) -> Optional[str]:
    try:
        res = subprocess.run(
            ["nvidia-smi", *args], capture_output=True, text=True, timeout=5.0,
            env={**os.environ, "LC_ALL": "C"},
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return res.stdout if res.returncode == 0 else None


def collect_gpu(
    pid: int, run: Callable[[Sequence[str]], Optional[str]] = _run_nvidia_smi
) -> Dict[str, Any]:
    used = run(["--query-gpu=memory.used", "--format=csv,noheader,nounits"])
    result: Dict[str, Any] = {
        "process_vram_mib": None,
        "gpu_memory_used_mib": parse_gpu_used(used) if used is not None else None,
        "source": None,
    }
    # compute-apps omits graphics-only (type G) contexts, so fall through.
    sources = (
        ("compute-apps", ["--query-compute-apps=pid,used_gpu_memory", "--format=csv,noheader,nounits"], parse_compute_apps),
        ("pmon", ["pmon", "-c", "1", "-s", "m"], parse_pmon),
        ("query-pids", ["-q", "-d", "PIDS"], parse_query_pids),
    )
    for source, args, parse in sources:
        text = run(args)
        mib = parse(text).get(pid) if text is not None else None
        if mib is not None:
            result.update(process_vram_mib=mib, source=source)
            break
    return result


def _read(path: str) -> str:
    return Path(path).read_text(encoding="utf-8", errors="replace")


def _read_cmdline(pid: int) -> List[str]:
    return [a for a in _read(f"/proc/{pid}/cmdline").split("\0") if a]


def list_processes() -> List[Dict[str, Any]]:
    procs = []
    for entry in os.listdir("/proc"):
        if not entry.isdigit():
            continue
        pid = int(entry)
        try:
            stat = _read(f"/proc/{pid}/stat")
            procs.append({
                "pid": pid,
                "ppid": int(stat.rsplit(")", 1)[1].split()[1]),
                "comm": _read(f"/proc/{pid}/comm").rstrip("\n"),
                "argv": _read_cmdline(pid),
            })
        except OSError:
            continue  # exited while scanning
    return procs


def resolve_pid(args: argparse.Namespace) -> int:
    if args.pid is not None:
        return args.pid
    if not args.name:
        raise ProbeError("pass --name <PROC_NAME> or --pid <PID>")
    return select_pid(list_processes(), args.name, os.getpid())


def read_cpu_sample(pid: int) -> Tuple[Tuple[int, float], int]:
    ticks, starttime = parse_stat(_read(f"/proc/{pid}/stat"))
    return (ticks, parse_uptime(_read("/proc/uptime"))), starttime


def collect_threads(pid: int) -> Dict[str, int]:
    names = []
    for tid in os.listdir(f"/proc/{pid}/task"):
        try:
            names.append(_read(f"/proc/{pid}/task/{tid}/comm").rstrip("\n"))
        except OSError:
            continue  # thread exited while scanning
    return group_threads(names)


def collect_fds(pid: int) -> Dict[str, Any]:
    counts: Counter = Counter()
    for fd in os.listdir(f"/proc/{pid}/fd"):
        try:
            counts[classify_fd(os.readlink(f"/proc/{pid}/fd/{fd}"))] += 1
        except OSError:
            continue  # closed while scanning
    return {"total": sum(counts.values()), "by_category": dict(counts.most_common())}


def collect_snapshot(
    pid: int, label: str, cpu_window: float, cpu_start: Optional[Tuple[int, float]] = None
) -> Tuple[Dict[str, Any], Tuple[int, float]]:
    """Build one snapshot. CPU % is measured since `cpu_start`, or over `cpu_window`.

    Also returns the closing CPU sample so `watch` can chain contiguous windows.
    """
    try:
        first, starttime = read_cpu_sample(pid)
        if cpu_start is None:
            cpu_start = first
            time.sleep(cpu_window)
        cpu_end, end_starttime = read_cpu_sample(pid)
        if end_starttime != starttime:
            raise ProbeError(f"pid {pid} was reused during sampling")
        buckets, top = summarize_mappings(parse_smaps(_read(f"/proc/{pid}/smaps")))
        snap = {
            "timestamp": dt.datetime.now(dt.timezone.utc).isoformat(timespec="milliseconds"),
            "pid": pid,
            "cmdline": " ".join(_read_cmdline(pid)),
            "label": label,
            "smaps_rollup": parse_smaps_rollup(_read(f"/proc/{pid}/smaps_rollup")),
            "buckets": buckets,
            "top_mappings": top,
            "status": parse_status(_read(f"/proc/{pid}/status")),
            "threads_by_name": collect_threads(pid),
            "fds": collect_fds(pid),
            "cpu_percent": cpu_percent(cpu_start, cpu_end, os.sysconf("SC_CLK_TCK")),
            "gpu": collect_gpu(pid),
        }
    except (FileNotFoundError, ProcessLookupError) as exc:
        raise ProbeError(f"pid {pid} does not exist or exited during sampling") from exc
    except PermissionError as exc:
        raise ProbeError(f"permission denied reading {exc.filename}") from exc
    return snap, cpu_end


# --- wakeups --------------------------------------------------------------


def parse_ctxt_switches(text: str) -> Tuple[int, int]:
    """Return (voluntary, nonvoluntary) context switches from a task's `status`."""
    vals = _parse_kv_ints(text, ("voluntary_ctxt_switches", "nonvoluntary_ctxt_switches"))
    return vals["voluntary_ctxt_switches"], vals["nonvoluntary_ctxt_switches"]


def collect_task_switches(pid: int) -> Dict[int, Dict[str, Any]]:
    tasks: Dict[int, Dict[str, Any]] = {}
    for entry in os.listdir(f"/proc/{pid}/task"):
        base = f"/proc/{pid}/task/{entry}"
        try:
            voluntary, nonvoluntary = parse_ctxt_switches(_read(f"{base}/status"))
            tasks[int(entry)] = {
                "comm": _read(f"{base}/comm").rstrip("\n"),
                "starttime": parse_stat(_read(f"{base}/stat"))[1],
                "voluntary": voluntary,
                "nonvoluntary": nonvoluntary,
            }
        except (FileNotFoundError, ProcessLookupError):
            continue  # thread exited while scanning
    return tasks


def compute_wakeups(
    pid: int,
    before: Dict[int, Dict[str, Any]],
    after: Dict[int, Dict[str, Any]],
    seconds: float,
) -> Dict[str, Any]:
    """Per-thread-group context-switch rates between two task samples.

    Threads born during the window (including a reused tid) count from zero. Threads that
    exited have no closing counters and are only reported as a count.
    """
    groups: Dict[str, List[int]] = {}
    started = 0
    for tid, task in after.items():
        prev = before.get(tid)
        if prev is None or prev["starttime"] != task["starttime"]:
            started += 1
            prev = {"voluntary": 0, "nonvoluntary": 0}
        name = "main" if tid == pid else next(iter(group_threads([task["comm"]])))
        acc = groups.setdefault(name, [0, 0, 0])
        acc[0] += 1
        acc[1] += task["voluntary"] - prev["voluntary"]
        acc[2] += task["nonvoluntary"] - prev["nonvoluntary"]
    exited = sum(
        1 for tid, task in before.items()
        if tid not in after or after[tid]["starttime"] != task["starttime"]
    )
    rows = [
        {
            "name": name, "threads": n,
            "voluntary_per_s": round(vol / seconds, 2),
            "nonvoluntary_per_s": round(nonvol / seconds, 2),
            "per_s": round((vol + nonvol) / seconds, 2),
        }
        for name, (n, vol, nonvol) in groups.items()
    ]
    rows.sort(key=lambda g: (-g["per_s"], g["name"]))
    return {
        "window_s": round(seconds, 2),
        "total_per_s": round(sum(v + nv for _, v, nv in groups.values()) / seconds, 2),
        "threads_started": started,
        "threads_exited": exited,
        "groups": rows,
    }


# --- summary / diff math --------------------------------------------------

SERIES_KEYS = (
    "rss_kib", "pss_kib", "anon_kib", "memfd_kib",
    "vram_mib", "threads", "fds", "cpu_percent",
)


def series_point(snap: Dict[str, Any], t: float) -> Dict[str, Any]:
    roll = snap["smaps_rollup"]
    return {
        "t": round(t, 2),
        "timestamp": snap["timestamp"],
        "rss_kib": roll["Rss"],
        "pss_kib": roll["Pss"],
        "anon_kib": roll["Anonymous"],
        "memfd_kib": snap["buckets"]["memfd_shm"]["Rss"],
        "vram_mib": snap["gpu"]["process_vram_mib"],
        "threads": snap["status"]["Threads"],
        "fds": snap["fds"]["total"],
        "cpu_percent": snap["cpu_percent"],
    }


def summarize_series(samples: Sequence[Dict[str, Any]]) -> Dict[str, Dict[str, Any]]:
    out = {}
    for key in SERIES_KEYS:
        values = [s.get(key) for s in samples]
        known = [v for v in values if v is not None]
        first, last = (values[0], values[-1]) if values else (None, None)
        out[key] = {
            "min": min(known) if known else None,
            "avg": round(sum(known) / len(known), 2) if known else None,
            "peak": max(known) if known else None,
            "final": last,
            "drift": None if first is None or last is None else round(last - first, 2),
        }
    return out


def compute_diff(before: Dict[str, Any], after: Dict[str, Any]) -> Dict[str, Any]:
    def sub(a: Optional[float], b: Optional[float]) -> Optional[float]:
        return None if a is None or b is None else round(b - a, 2)

    br, ar = before["smaps_rollup"], after["smaps_rollup"]
    bt, at = before["threads_by_name"], after["threads_by_name"]
    thread_delta = {n: at.get(n, 0) - bt.get(n, 0) for n in bt.keys() | at.keys()}
    ordered = sorted(thread_delta.items(), key=lambda kv: (-abs(kv[1]), kv[0]))
    bf, af = before["fds"], after["fds"]
    categories = bf["by_category"].keys() | af["by_category"].keys()
    return {
        "mib": {
            title: (ar[key] - br[key]) / 1024
            for title, key in (
                ("RSS", "Rss"), ("PSS", "Pss"),
                ("Anonymous", "Anonymous"), ("Private_Dirty", "Private_Dirty"),
            )
        },
        "buckets": {
            b: {k: (after["buckets"][b][k] - before["buckets"][b][k]) / 1024 for k in MAP_KEYS}
            for b in BUCKETS
        },
        "vram_mib": sub(before["gpu"]["process_vram_mib"], after["gpu"]["process_vram_mib"]),
        "gpu_used_mib": sub(before["gpu"]["gpu_memory_used_mib"], after["gpu"]["gpu_memory_used_mib"]),
        "threads": after["status"]["Threads"] - before["status"]["Threads"],
        "threads_added": [kv for kv in ordered if kv[1] > 0][:10],
        "threads_removed": [kv for kv in ordered if kv[1] < 0][:10],
        "fds": af["total"] - bf["total"],
        "fds_by_category": {
            c: af["by_category"].get(c, 0) - bf["by_category"].get(c, 0) for c in sorted(categories)
        },
        "cpu_percent": sub(before["cpu_percent"], after["cpu_percent"]),
    }


# --- output ---------------------------------------------------------------


def fmt_mib(kib: Optional[float]) -> str:
    return "N/A" if kib is None else f"{kib / 1024:.1f}"


def fmt_num(value: Optional[float], digits: int = 0) -> str:
    return "N/A" if value is None else f"{value:.{digits}f}"


def fmt_delta(value: Optional[float], unit: str = "", digits: int = 1) -> str:
    return "N/A" if value is None else f"{value:+.{digits}f}{unit}"


def format_snapshot(snap: Dict[str, Any]) -> str:
    roll, status, gpu = snap["smaps_rollup"], snap["status"], snap["gpu"]
    out = [
        f"== {snap['label']}  pid {snap['pid']}  {snap['timestamp']}",
        f"   {snap['cmdline']}",
        "",
        "smaps_rollup (MiB)",
    ]
    for i in range(0, len(ROLLUP_KEYS), 4):
        out.append("  " + "  ".join(f"{k:<13} {fmt_mib(roll[k]):>8}" for k in ROLLUP_KEYS[i:i + 4]))
    out += ["", f"{'bucket (MiB)':<14} {'RSS':>9} {'PSS':>9} {'PrivDirty':>10}"]
    for name, b in snap["buckets"].items():
        out.append(f"  {name:<12} {fmt_mib(b['Rss']):>9} {fmt_mib(b['Pss']):>9} {fmt_mib(b['Private_Dirty']):>10}")
    out += ["", f"{'top 10 by PSS (MiB)':<20} {'RSS':>7} {'PSS':>7} {'PrivDirty':>10}  path"]
    for m in snap["top_mappings"]:
        out.append(f"  {'':<18} {fmt_mib(m['Rss']):>7} {fmt_mib(m['Pss']):>7} {fmt_mib(m['Private_Dirty']):>10}  {m['path']}")
    out += [
        "",
        f"status   VmRSS {fmt_mib(status['VmRSS'])} MiB  VmSize {fmt_mib(status['VmSize'])} MiB  "
        f"VmSwap {fmt_mib(status['VmSwap'])} MiB  Threads {status['Threads']}",
        f"cpu      {fmt_num(snap['cpu_percent'], 2)} %  (100% = one core)",
        f"vram     process {fmt_num(gpu['process_vram_mib'])} MiB (source: {gpu['source'] or 'N/A'})  "
        f"gpu total used {fmt_num(gpu['gpu_memory_used_mib'])} MiB",
        f"fds      {snap['fds']['total']}  "
        + "  ".join(f"{c}: {n}" for c, n in snap["fds"]["by_category"].items()),
        "threads by name",
    ]
    out += [f"  {n}: {c}" for n, c in snap["threads_by_name"].items()]
    return "\n".join(out)


def format_sample(p: Dict[str, Any]) -> str:
    return (
        f"t={p['t']:7.1f}s  RSS {fmt_mib(p['rss_kib']):>7}  PSS {fmt_mib(p['pss_kib']):>7}  "
        f"Anon {fmt_mib(p['anon_kib']):>7}  memfd {fmt_mib(p['memfd_kib']):>6}  "
        f"VRAM {fmt_num(p['vram_mib']):>4}  Threads {p['threads']:>3}  FDs {p['fds']:>4}  "
        f"CPU% {fmt_num(p['cpu_percent'], 2):>6}"
    )


def format_summary(summary: Dict[str, Dict[str, Any]]) -> str:
    rows = (
        ("RSS MiB", "rss_kib", 1024), ("PSS MiB", "pss_kib", 1024),
        ("Anon MiB", "anon_kib", 1024), ("memfd MiB", "memfd_kib", 1024),
        ("VRAM MiB", "vram_mib", 1), ("Threads", "threads", 1),
        ("FDs", "fds", 1), ("CPU %", "cpu_percent", 1),
    )
    out = [f"{'summary':<10} {'min':>9} {'avg':>9} {'peak':>9} {'final':>9} {'drift':>9}"]
    for title, key, scale in rows:
        s = summary[key]
        cells = [fmt_num(None if s[c] is None else s[c] / scale, 2) for c in ("min", "avg", "peak", "final")]
        drift = fmt_delta(None if s["drift"] is None else s["drift"] / scale, digits=2)
        out.append(f"{title:<10} " + " ".join(f"{c:>9}" for c in [*cells, drift]))
    return "\n".join(out)


def format_diff(diff: Dict[str, Any], before: Dict[str, Any], after: Dict[str, Any]) -> str:
    out = [f"== diff  {before['label']} (pid {before['pid']})  ->  {after['label']} (pid {after['pid']})"]
    out += [f"  {k:<14} {fmt_delta(v, ' MiB'):>12}" for k, v in diff["mib"].items()]
    out += ["", f"{'bucket (MiB)':<14} {'RSS':>9} {'PSS':>9} {'PrivDirty':>10}"]
    for name, b in diff["buckets"].items():
        out.append(f"  {name:<12} {fmt_delta(b['Rss']):>9} {fmt_delta(b['Pss']):>9} {fmt_delta(b['Private_Dirty']):>10}")
    out += [
        "",
        f"  {'VRAM':<14} {fmt_delta(diff['vram_mib'], ' MiB'):>12}   (gpu total used {fmt_delta(diff['gpu_used_mib'], ' MiB')})",
        f"  {'Threads':<14} {fmt_delta(diff['threads'], digits=0):>12}",
    ]
    for title, key in (("added", "threads_added"), ("removed", "threads_removed")):
        out += [f"    {title}: {n} {d:+d}" for n, d in diff[key]]
    changed = "  ".join(f"{c}: {d:+d}" for c, d in diff["fds_by_category"].items() if d)
    out += [
        f"  {'Open FDs':<14} {fmt_delta(diff['fds'], digits=0):>12}   {changed}".rstrip(),
        f"  {'CPU %':<14} {fmt_delta(diff['cpu_percent'], ' pp', 2):>12}",
    ]
    return "\n".join(out)


def format_wakeups(pid: int, result: Dict[str, Any]) -> str:
    out = [
        f"== wakeups  pid {pid}  window {result['window_s']:.1f}s  (context switches/s)",
        f"{'thread group':<18} {'threads':>7}  {'voluntary':>9}  {'nonvoluntary':>12}  {'total':>7}",
    ]
    for g in result["groups"]:
        out.append(
            f"  {g['name']:<16} {g['threads']:>7}  {g['voluntary_per_s']:>9.2f}  "
            f"{g['nonvoluntary_per_s']:>12.2f}  {g['per_s']:>7.2f}"
        )
    out += [
        f"  {'TOTAL':<50} {result['total_per_s']:>7.2f}",
        f"threads started during window: {result['threads_started']}, "
        f"exited (not counted): {result['threads_exited']}",
    ]
    return "\n".join(out)


# --- commands -------------------------------------------------------------


def _write_json(path: str, data: Any) -> None:
    Path(path).write_text(json.dumps(data, indent=2) + "\n", encoding="utf-8")
    print(f"\nwrote {path}")


def cmd_snapshot(args: argparse.Namespace) -> int:
    snap, _ = collect_snapshot(resolve_pid(args), args.label, args.cpu_window)
    print(format_snapshot(snap))
    if args.out:
        _write_json(args.out, snap)
    return 0


def cmd_watch(args: argparse.Namespace) -> int:
    pid = resolve_pid(args)
    samples: List[Dict[str, Any]] = []
    cpu_prev: Optional[Tuple[int, float]] = None
    stopped: Optional[str] = None
    t0 = time.monotonic()
    tick = 0
    try:
        while True:
            # After the first sample, CPU % covers the whole gap since the previous one.
            snap, cpu_prev = collect_snapshot(pid, "watch", args.cpu_window, cpu_prev)
            point = series_point(snap, time.monotonic() - t0)
            samples.append(point)
            print(format_sample(point), flush=True)
            tick += 1
            if tick * args.interval > args.duration + 1e-9:
                break
            time.sleep(max(0.0, t0 + tick * args.interval - time.monotonic()))
    except ProbeError as exc:
        if not samples:
            raise
        stopped = str(exc)
    except KeyboardInterrupt:
        if not samples:
            raise
        stopped = "interrupted"
    if stopped:
        print(f"stopped early: {stopped}", file=sys.stderr)
    summary = summarize_series(samples)
    print("\n" + format_summary(summary))
    if args.out:
        _write_json(args.out, {
            "pid": pid, "interval": args.interval, "duration": args.duration,
            "stopped_early": stopped, "samples": samples, "summary": summary,
        })
    return 1 if stopped else 0


def cmd_wakeups(args: argparse.Namespace) -> int:
    pid = resolve_pid(args)
    try:
        _, starttime = read_cpu_sample(pid)
        t0 = time.monotonic()
        before = collect_task_switches(pid)
        time.sleep(args.window)
        after = collect_task_switches(pid)
        elapsed = time.monotonic() - t0
        if read_cpu_sample(pid)[1] != starttime:
            raise ProbeError(f"pid {pid} was reused during sampling")
    except (FileNotFoundError, ProcessLookupError) as exc:
        raise ProbeError(f"pid {pid} does not exist or exited during sampling") from exc
    except PermissionError as exc:
        raise ProbeError(f"permission denied reading {exc.filename}") from exc
    result = compute_wakeups(pid, before, after, elapsed)
    print(format_wakeups(pid, result))
    if args.out:
        _write_json(args.out, {"pid": pid, **result})
    return 0


def cmd_diff(args: argparse.Namespace) -> int:
    try:
        before, after = (json.loads(_read(p)) for p in (args.before, args.after))
        diff = compute_diff(before, after)
    except (OSError, ValueError) as exc:
        raise ProbeError(f"cannot read snapshot: {exc}") from exc
    except (KeyError, TypeError) as exc:
        raise ProbeError(f"not a `snapshot --out` JSON file (missing {exc})") from exc
    print(format_diff(diff, before, after))
    return 0


def _positive(text: str) -> float:
    value = float(text)
    if not 0 < value < float("inf"):
        raise argparse.ArgumentTypeError("must be a positive number of seconds")
    return value


def parse_args(argv: Optional[Sequence[str]] = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--self-test", action="store_true", help="run offline deterministic unit tests")
    sub = parser.add_subparsers(dest="command")

    target = argparse.ArgumentParser(add_help=False)
    target.add_argument("--name", help="process name (comm or argv[0] basename)")
    target.add_argument("--pid", type=int, help="explicit PID; overrides --name")
    target.add_argument("--out", help="write structured JSON here")
    target.add_argument("--cpu-window", type=_positive, default=0.5, help="CPU sampling window in seconds (default 0.5)")

    snap = sub.add_parser("snapshot", parents=[target], help="one-shot resource snapshot")
    snap.add_argument("--label", required=True)
    snap.set_defaults(func=cmd_snapshot)

    watch = sub.add_parser("watch", parents=[target], help="time-series sampling")
    watch.add_argument("--interval", type=_positive, default=2.0)
    watch.add_argument("--duration", type=_positive, default=20.0)
    watch.set_defaults(func=cmd_watch)

    wakeups = sub.add_parser("wakeups", help="per-thread-group wakeups/s (context switches)")
    wakeups.add_argument("--name", help="process name (comm or argv[0] basename)")
    wakeups.add_argument("--pid", type=int, help="explicit PID; overrides --name")
    wakeups.add_argument("--out", help="write structured JSON here")
    wakeups.add_argument("--window", type=_positive, default=10.0, help="sampling window in seconds (default 10)")
    wakeups.set_defaults(func=cmd_wakeups)

    diff = sub.add_parser("diff", help="compare two snapshot JSON files")
    diff.add_argument("before")
    diff.add_argument("after")
    diff.set_defaults(func=cmd_diff)

    args = parser.parse_args(argv)
    if not args.self_test and args.command is None:
        parser.error("choose snapshot, watch, wakeups, diff, or --self-test")
    return args


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = parse_args(argv)
    if args.self_test:
        return run_self_test()
    try:
        return args.func(args)
    except ProbeError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 2
    except KeyboardInterrupt:
        return 130


# --- self-test ------------------------------------------------------------

FIX_ROLLUP = """\
55d0c0000000-7ffd00000000 ---p 00000000 00:00 0                          [rollup]
Rss:              204800 kB
Pss:              153600 kB
Pss_Dirty:         90000 kB
Shared_Clean:      40960 kB
Shared_Dirty:       1024 kB
Private_Clean:     20480 kB
Private_Dirty:    142336 kB
Anonymous:        102400 kB
SwapPss:             999 kB
Swap:               2048 kB
"""


def _fix_map(header: str, rss: int, pss: int, dirty: int) -> str:
    return (
        f"{header}\nSize: 99999 kB\nRss: {rss} kB\nPss: {pss} kB\nPss_Dirty: 7777 kB\n"
        f"Private_Dirty: {dirty} kB\nTHPeligible: 0\nVmFlags: rd wr mr\n"
    )


FIX_SMAPS = "".join(
    [
        _fix_map("00400000-00500000 r-xp 00000000 08:01 1    /usr/bin/ratrix", 1000, 900, 10),
        _fix_map("01000000-02000000 rw-p 00000000 00:00 0    [heap]", 5000, 5000, 4800),
        _fix_map("7f0000000000-7f0004000000 rw-p 00000000 00:00 0 ", 3000, 3000, 3000),
        _fix_map("7f0005000000-7f0006000000 rw-p 00000000 00:00 0    [anon:glibc]", 200, 200, 200),
        _fix_map("7f0010000000-7f0011000000 r-xp 00000000 08:01 2    /usr/lib/libc.so.6", 800, 100, 4),
        _fix_map("7f0011000000-7f0012000000 r-xp 00000000 08:01 2    /usr/lib/libc.so.6", 200, 50, 6),
        _fix_map("7f0020000000-7f0021000000 rw-s 00000000 00:05 3    /dev/nvidia0", 640, 640, 0),
        _fix_map("7f0030000000-7f0031000000 rw-s 00000000 00:01 4    /memfd:wayland-shm (deleted)", 400, 300, 20),
        _fix_map("7f0040000000-7f0041000000 rw-s 00000000 08:01 5    /tmp/x/store.sqlite3-shm", 32, 16, 0),
        _fix_map("7ffd00000000-7ffd00021000 rw-p 00000000 00:00 0    [stack]", 132, 132, 132),
    ]
)

FIX_STATUS = """\
Name:\tratrix
Pid:\t4242
VmSize:\t 2048000 kB
VmRSS:\t  204800 kB
VmSwap:\t    2048 kB
Threads:\t37
"""


def _fix_stat(utime: int, stime: int, start: int = 5555) -> str:
    rest = ["S"] + ["0"] * 10 + [str(utime), str(stime)] + ["0"] * 6 + [str(start), "0", "0"]
    return "4242 (evil ) name (x) " + " ".join(rest) + "\n"


FIX_THREADS = (
    ["tokio-runtime-w"] * 16
    + [f"webrtc-{i}" for i in range(8)]
    + ["ratrix", "pw-data-loop"]
)

FIX_COMPUTE = "7319, 291\n1474, 94\n7319, 9\n8000, [N/A]\n"

FIX_PMON = """\
# gpu         pid   type     sm    mem    enc    dec    jpg    ofa     fb   ccpm    command
# Idx           #    C/G      %      %      %      %      %      %     MB     MB    name
    0       1488     G      -      -      -      -      -      -     69      0    plasmashell
    0       2696     G      6      2      -      -      -      -    184      0    firefox
    1       2696     G      -      -      -      -      -      -     16      0    firefox
    0          -     -      -      -      -      -      -      -      -      -    -
"""

FIX_PMON_NARROW = """\
# gpu        pid  type    fb  ccpm   command
# Idx          #   C/G    MB    MB   name
    0       1488     G    70     0   plasmashell
"""

FIX_QUERY_PIDS = """\
GPU 00000000:2B:00.0
    Processes
        GPU instance ID                   : N/A
        Process ID                        : 1488
            Type                          : G
            Name                          : /usr/bin/plasmashell
            Used GPU Memory               : 69 MiB
        GPU instance ID                   : N/A
        Process ID                        : 1783
            Type                          : G
            Name                          : /usr/bin/Xwayland
            Used GPU Memory               : N/A
"""


def _fix_snapshot(scale: int, threads: Dict[str, int], vram: Optional[float], cpu: float) -> Dict[str, Any]:
    bucket = lambda v: {"Rss": v, "Pss": v, "Private_Dirty": v}
    return {
        "label": f"s{scale}",
        "pid": 1,
        "smaps_rollup": {k: 1024 * scale for k in ROLLUP_KEYS},
        "buckets": {b: bucket(512 * scale) for b in BUCKETS},
        "threads_by_name": threads,
        "status": {"Threads": sum(threads.values())},
        "fds": {"total": 10 * scale, "by_category": {"socket": 10 * scale}},
        "cpu_percent": cpu,
        "gpu": {"process_vram_mib": vram, "gpu_memory_used_mib": 700.0},
    }


def run_self_test() -> int:
    results: List[Tuple[str, bool, str]] = []

    def check(name: str, fn: Callable[[], Any], expected: Any) -> None:
        try:
            got = fn()
        except (Exception, SystemExit) as exc:  # a missing function or subcommand is a failed check
            results.append((name, False, f"{type(exc).__name__}: {exc}"))
            return
        results.append((name, got == expected, f"expected {expected!r}, got {got!r}"))

    # smaps_rollup
    check(
        "rollup: all keys, exact names",
        lambda: parse_smaps_rollup(FIX_ROLLUP),
        {
            "Rss": 204800, "Pss": 153600, "Private_Dirty": 142336, "Private_Clean": 20480,
            "Shared_Dirty": 1024, "Shared_Clean": 40960, "Anonymous": 102400, "Swap": 2048,
        },
    )

    # bucket classification
    for path, bucket in [
        ("[heap]", "heap"),
        ("", "anon"),
        ("[anon:glibc malloc]", "anon"),
        ("[stack]", "stack"),
        ("[stack:123]", "stack"),
        ("/memfd:pipewire-memfd (deleted)", "memfd_shm"),
        ("/dev/shm/lttng-ust", "memfd_shm"),
        ("anon_inode:dmabuf", "memfd_shm"),
        ("/dmabuf:", "memfd_shm"),
        ("[anon_shmem:wl]", "memfd_shm"),
        ("/run/user/1000/wayland-cursor-shared-AbC (deleted)", "memfd_shm"),
        ("/dev/nvidiactl", "gpu_drm"),
        ("/dev/dri/renderD128", "gpu_drm"),
        ("/usr/lib/libfoo.so", "shared_libs"),
        ("/usr/lib/libfoo.so.1.2 (deleted)", "shared_libs"),
        ("/x/app.db", "sqlite_db"),
        ("/x/state.sqlite3", "sqlite_db"),
        ("/x/state.sqlite3-wal", "sqlite_db"),
        ("/x/state.db-shm", "sqlite_db"),
        ("/usr/bin/ratrix", "binary_other"),
        ("/usr/share/fonts/a.ttf", "binary_other"),
        ("[vdso]", "binary_other"),
    ]:
        check(f"classify {path!r}", lambda p=path: classify_mapping(p), bucket)

    # smaps
    def buckets() -> Dict[str, Any]:
        return summarize_mappings(parse_smaps(FIX_SMAPS))[0]

    check("smaps: heap", lambda: buckets()["heap"], {"Rss": 5000, "Pss": 5000, "Private_Dirty": 4800})
    check("smaps: anon sums unnamed + named anon", lambda: buckets()["anon"], {"Rss": 3200, "Pss": 3200, "Private_Dirty": 3200})
    check("smaps: stack", lambda: buckets()["stack"]["Rss"], 132)
    check("smaps: libs", lambda: buckets()["shared_libs"], {"Rss": 1000, "Pss": 150, "Private_Dirty": 10})
    check("smaps: gpu", lambda: buckets()["gpu_drm"]["Rss"], 640)
    check("smaps: memfd", lambda: buckets()["memfd_shm"]["Pss"], 300)
    check("smaps: sqlite", lambda: buckets()["sqlite_db"]["Pss"], 16)
    check("smaps: binary", lambda: buckets()["binary_other"]["Rss"], 1000)
    check(
        "smaps: dirty sub-buckets in MiB",
        lambda: summarize_dirty_buckets_mb(buckets()),
        {
            "gpu_drm_dirty_mb": 0.0,
            "memfd_shm_dirty_mb": 0.02,
            "shared_lib_dirty_mb": 0.01,
            "stack_dirty_mb": 0.13,
            "binary_other_dirty_mb": 0.01,
        },
    )
    check(
        "smaps: buckets conserve total Rss",
        lambda: sum(b["Rss"] for b in buckets().values()),
        1000 + 5000 + 3000 + 200 + 800 + 200 + 640 + 400 + 32 + 132,
    )
    check(
        "smaps: top mappings ordered by Pss",
        lambda: [m["path"] for m in summarize_mappings(parse_smaps(FIX_SMAPS))[1][:3]],
        ["[heap]", "[anon]", "/usr/bin/ratrix"],
    )
    check(
        "smaps: same-path segments merged",
        lambda: [m for m in summarize_mappings(parse_smaps(FIX_SMAPS))[1] if m["path"].endswith("/libc.so.6")],
        [{"path": "/usr/lib/libc.so.6", "Rss": 1000, "Pss": 150, "Private_Dirty": 10}],
    )
    check(
        "smaps: top capped at 10",
        lambda: len(summarize_mappings([
            {"path": f"/f{i}", "Rss": i, "Pss": i, "Private_Dirty": 0} for i in range(15)
        ])[1]),
        10,
    )

    # status, stat, cpu
    check(
        "status",
        lambda: parse_status(FIX_STATUS),
        {"VmRSS": 204800, "VmSize": 2048000, "VmSwap": 2048, "Threads": 37},
    )
    check("stat: comm with spaces and parens", lambda: parse_stat(_fix_stat(120, 30)), (150, 5555))
    check("uptime", lambda: parse_uptime("12345.67 9999.00\n"), 12345.67)
    check("cpu: one full core", lambda: cpu_percent((100, 10.0), (150, 10.5), 100), 100.0)
    check("cpu: multi core", lambda: cpu_percent((100, 10.0), (500, 12.0), 100), 200.0)
    check("cpu: idle", lambda: cpu_percent((100, 10.0), (100, 12.0), 100), 0.0)
    check("cpu: zero window", lambda: cpu_percent((100, 10.0), (100, 10.0), 100), None)

    # threads
    check(
        "threads: grouped, numeric suffix folded",
        lambda: group_threads(FIX_THREADS),
        {"tokio-runtime-w": 16, "webrtc": 8, "pw-data-loop": 1, "ratrix": 1},
    )
    check("threads: all-digit name kept", lambda: group_threads(["123"]), {"123": 1})

    # fds
    for target, cat in [
        ("socket:[123]", "socket"),
        ("pipe:[99]", "pipe"),
        ("anon_inode:[eventfd]", "anon_inode"),
        ("/dmabuf:", "anon_inode"),
        ("/memfd:foo (deleted)", "memfd"),
        ("/dev/nvidia0", "device"),
        ("/dev/shm/foo", "file"),
        ("/home/u/a.txt", "file"),
    ]:
        check(f"fd {target!r}", lambda t=target: classify_fd(t), cat)

    # process resolution
    def proc(pid: int, ppid: int, comm: str, argv: List[str]) -> Dict[str, Any]:
        return {"pid": pid, "ppid": ppid, "comm": comm, "argv": argv}

    check("resolve: by comm", lambda: select_pid([proc(5, 1, "ratrix", [])], "ratrix", 999), 5)
    check("resolve: by argv0 basename", lambda: select_pid([proc(5, 1, "main", ["/opt/ratrix"])], "ratrix", 999), 5)
    check("resolve: long name vs 15-char comm", lambda: select_pid([proc(5, 1, "a-very-long-pro", [])], "a-very-long-process", 999), 5)
    check(
        "resolve: argument mention is not a match",
        lambda: select_pid([proc(5, 1, "ratrix", []), proc(6, 1, "tail", ["tail", "ratrix"])], "ratrix", 999),
        5,
    )
    check(
        "resolve: probe excluded",
        lambda: select_pid([
            proc(5, 1, "ratrix", []),
            proc(7, 1, "ratrix", ["python3", "scripts/ratrix_mem_probe.py"]),
        ], "ratrix", 999),
        5,
    )
    check(
        "resolve: own pid excluded",
        lambda: select_pid([proc(5, 1, "ratrix", []), proc(999, 1, "ratrix", [])], "ratrix", 999),
        5,
    )
    check(
        "resolve: related tree picks root",
        lambda: select_pid([proc(8, 5, "ratrix", []), proc(5, 1, "ratrix", [])], "ratrix", 999),
        5,
    )

    def error_of(procs: List[Dict[str, Any]]) -> str:
        try:
            select_pid(procs, "ratrix", 999)
        except ProbeError as exc:
            return str(exc)
        return "no error"

    check(
        "resolve: unrelated matches list candidates",
        lambda: all(s in error_of([proc(5, 1, "ratrix", []), proc(9, 1, "ratrix", [])]) for s in ("multiple", "5", "9", "--pid")),
        True,
    )
    check("resolve: none", lambda: "no process" in error_of([]), True)

    # nvidia-smi
    check("nvidia: compute-apps sums pid", lambda: parse_compute_apps(FIX_COMPUTE).get(7319), 300.0)
    check("nvidia: compute-apps [N/A] skipped", lambda: 8000 in parse_compute_apps(FIX_COMPUTE), False)
    check("nvidia: pmon sums across GPUs", lambda: parse_pmon(FIX_PMON), {1488: 69.0, 2696: 200.0})
    check("nvidia: pmon column from header", lambda: parse_pmon(FIX_PMON_NARROW), {1488: 70.0})
    check("nvidia: -q -d PIDS", lambda: parse_query_pids(FIX_QUERY_PIDS), {1488: 69.0})
    check("nvidia: gpu memory.used sums GPUs", lambda: parse_gpu_used("717\n100\n"), 817.0)
    check("nvidia: gpu memory.used N/A", lambda: parse_gpu_used("[N/A]\n"), None)

    def runner(outputs: Dict[str, str]) -> Callable[[Sequence[str]], Optional[str]]:
        def run(args: Sequence[str]) -> Optional[str]:
            for key, out in outputs.items():
                if any(key in a for a in args):
                    return out
            return None
        return run

    check(
        "nvidia: compute-apps hit",
        lambda: collect_gpu(7319, runner({"compute-apps": FIX_COMPUTE, "memory.used": "717\n"})),
        {"process_vram_mib": 300.0, "gpu_memory_used_mib": 717.0, "source": "compute-apps"},
    )
    check(
        "nvidia: graphics-only falls back to pmon",
        lambda: collect_gpu(2696, runner({"compute-apps": FIX_COMPUTE, "pmon": FIX_PMON})),
        {"process_vram_mib": 200.0, "gpu_memory_used_mib": None, "source": "pmon"},
    )
    check(
        "nvidia: falls back to -q -d PIDS",
        lambda: collect_gpu(1488, runner({"compute-apps": "", "PIDS": FIX_QUERY_PIDS})),
        {"process_vram_mib": 69.0, "gpu_memory_used_mib": None, "source": "query-pids"},
    )
    check(
        "nvidia: pid not listed",
        lambda: collect_gpu(1, runner({"compute-apps": FIX_COMPUTE, "pmon": FIX_PMON, "memory.used": "717\n"})),
        {"process_vram_mib": None, "gpu_memory_used_mib": 717.0, "source": None},
    )
    check(
        "nvidia: absent",
        lambda: collect_gpu(1, runner({})),
        {"process_vram_mib": None, "gpu_memory_used_mib": None, "source": None},
    )

    # watch summary
    series = [
        {"rss_kib": 100, "threads": 10, "vram_mib": None},
        {"rss_kib": 400, "threads": 14, "vram_mib": 50.0},
        {"rss_kib": 250, "threads": 12, "vram_mib": 80.0},
    ]
    check(
        "summary: min/avg/peak/final/drift",
        lambda: summarize_series(series)["rss_kib"],
        {"min": 100, "avg": 250.0, "peak": 400, "final": 250, "drift": 150},
    )
    check(
        "summary: drift needs both endpoints",
        lambda: summarize_series(series)["vram_mib"],
        {"min": 50.0, "avg": 65.0, "peak": 80.0, "final": 80.0, "drift": None},
    )
    check("summary: empty", lambda: summarize_series([])["rss_kib"]["peak"], None)

    # diff
    before = _fix_snapshot(1, {"tokio": 16, "webrtc": 8}, 100.0, 1.5)
    after = _fix_snapshot(3, {"tokio": 16, "nvenc": 3}, 291.0, 0.25)
    check("diff: RSS MiB", lambda: compute_diff(before, after)["mib"]["RSS"], 2.0)
    check("diff: negative", lambda: compute_diff(after, before)["mib"]["PSS"], -2.0)
    check("diff: Anonymous", lambda: compute_diff(before, after)["mib"]["Anonymous"], 2.0)
    check("diff: Private_Dirty", lambda: compute_diff(before, after)["mib"]["Private_Dirty"], 2.0)
    check(
        "diff: every bucket, every metric",
        lambda: compute_diff(before, after)["buckets"],
        {b: {"Rss": 1.0, "Pss": 1.0, "Private_Dirty": 1.0} for b in BUCKETS},
    )
    check("diff: VRAM", lambda: compute_diff(before, after)["vram_mib"], 191.0)
    check(
        "diff: VRAM null is not zero",
        lambda: compute_diff(_fix_snapshot(1, {}, None, 0.0), after)["vram_mib"],
        None,
    )
    check("diff: threads", lambda: compute_diff(before, after)["threads"], -5)
    check("diff: added threads", lambda: compute_diff(before, after)["threads_added"], [("nvenc", 3)])
    check("diff: removed threads", lambda: compute_diff(before, after)["threads_removed"], [("webrtc", -8)])
    check("diff: fds", lambda: compute_diff(before, after)["fds"], 20)
    check("diff: cpu", lambda: compute_diff(before, after)["cpu_percent"], -1.25)
    check("format: signed plus", lambda: fmt_delta(2.0, " MiB"), "+2.0 MiB")
    check("format: signed minus", lambda: fmt_delta(-2.0, " MiB"), "-2.0 MiB")
    check("format: unknown", lambda: fmt_delta(None, " MiB"), "N/A")

    # wakeups
    def th(comm: str, start: int, vol: int, nonvol: int) -> Dict[str, Any]:
        return {"comm": comm, "starttime": start, "voluntary": vol, "nonvoluntary": nonvol}

    check(
        "wakeups: status counters, exact keys",
        lambda: parse_ctxt_switches(
            "Name:\tx\nvoluntary_ctxt_switches:\t120\nnonvoluntary_ctxt_switches:\t7\n"
        ),
        (120, 7),
    )
    w_before = {
        42: th("ratrix", 1, 100, 10),
        43: th("Worker-0", 1, 50, 0),
        44: th("Worker-11", 1, 80, 0),
        45: th("blocking-1", 1, 200, 0),
        46: th("gone", 1, 999, 9),
        47: th("reused", 1, 5000, 0),
    }
    w_after = {
        42: th("ratrix", 1, 104, 11),
        43: th("Worker-0", 1, 60, 0),
        44: th("Worker-11", 1, 110, 0),
        45: th("blocking-1", 1, 220, 0),
        47: th("reused", 2, 6, 0),
        48: th("fresh", 3, 3, 1),
    }

    def wk() -> Dict[str, Any]:
        return compute_wakeups(42, w_before, w_after, 10.0)

    def wk_group(name: str) -> Any:
        return next((g for g in wk()["groups"] if g["name"] == name), None)

    check(
        "wakeups: main thread is its own group",
        lambda: wk_group("main"),
        {"name": "main", "threads": 1, "voluntary_per_s": 0.4, "nonvoluntary_per_s": 0.1, "per_s": 0.5},
    )
    check(
        "wakeups: numbered threads fold into one group",
        lambda: wk_group("Worker"),
        {"name": "Worker", "threads": 2, "voluntary_per_s": 4.0, "nonvoluntary_per_s": 0.0, "per_s": 4.0},
    )
    check("wakeups: exited thread contributes nothing", lambda: wk_group("gone"), None)
    check("wakeups: thread born in window counts from zero", lambda: wk_group("fresh")["per_s"], 0.4)
    check("wakeups: reused tid counts from zero, never negative", lambda: wk_group("reused")["per_s"], 0.6)
    check("wakeups: total", lambda: wk()["total_per_s"], 7.5)
    check("wakeups: started includes reused tid", lambda: wk()["threads_started"], 2)
    check("wakeups: exited includes reused tid", lambda: wk()["threads_exited"], 2)
    check(
        "wakeups: groups sorted by rate then name",
        lambda: [g["name"] for g in wk()["groups"]],
        ["Worker", "blocking", "reused", "main", "fresh"],
    )
    check(
        "wakeups: idle thread is still listed",
        lambda: compute_wakeups(1, {2: th("Timer", 1, 9, 0)}, {2: th("Timer", 1, 9, 0)}, 5.0)["groups"],
        [{"name": "Timer", "threads": 1, "voluntary_per_s": 0.0, "nonvoluntary_per_s": 0.0, "per_s": 0.0}],
    )
    check(
        "wakeups: rate uses the measured window",
        lambda: compute_wakeups(1, {1: th("x", 1, 0, 0)}, {1: th("x", 1, 10, 0)}, 2.5)["total_per_s"],
        4.0,
    )
    check(
        "wakeups: output table",
        lambda: format_wakeups(42, {
            "window_s": 10.0, "total_per_s": 4.5, "threads_started": 1, "threads_exited": 2,
            "groups": [
                {"name": "Worker", "threads": 12, "voluntary_per_s": 4.0, "nonvoluntary_per_s": 0.0, "per_s": 4.0},
                {"name": "main", "threads": 1, "voluntary_per_s": 0.4, "nonvoluntary_per_s": 0.1, "per_s": 0.5},
            ],
        }),
        "== wakeups  pid 42  window 10.0s  (context switches/s)\n"
        "thread group       threads  voluntary  nonvoluntary    total\n"
        "  Worker                12       4.00          0.00     4.00\n"
        "  main                   1       0.40          0.10     0.50\n"
        "  TOTAL                                                 4.50\n"
        "threads started during window: 1, exited (not counted): 2",
    )
    check(
        "wakeups: cli defaults",
        lambda: (lambda a: (a.pid, a.window))(parse_args(["wakeups", "--pid", "7"])),
        (7, 10.0),
    )

    failed = [(name, detail) for name, ok, detail in results if not ok]
    for name, detail in failed:
        print(f"[ratrix_mem_probe --self-test] FAIL {name}: {detail}", file=sys.stderr)
    print(f"[ratrix_mem_probe --self-test] {len(results) - len(failed)}/{len(results)} checks passed")
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
