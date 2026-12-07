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
from pathlib import Path
from typing import Any, Dict, List, Optional, Tuple


CLK_TCK = os.sysconf("SC_CLK_TCK") if hasattr(os, "sysconf") else 100
ANSI_ESCAPE_RE = re.compile(r"\x1B(?:[@-Z\\-_]|\[[0-?]*[ -/]*[@-~])")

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
        "--idle-secs",
        type=float,
        default=8.0,
        help="Idle sampling duration in seconds (default: 8)",
    )
    p.add_argument(
        "--interactive-call-secs",
        type=float,
        default=0.0,
        help="Optional interactive call/screenshare sampling window in seconds (default: 0)",
    )
    p.add_argument(
        "--require-nvenc",
        action="store_true",
        help="Assert Nvenc in runtime_backends and Nvenc[H264] in encoders",
    )
    return p.parse_args(argv)


def main(argv: Optional[List[str]] = None) -> int:
    args = parse_args(argv)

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
    parsed: Dict[str, Any] = {
        "t_hw_caps_s": None,
        "t_sliding_sync_start_s": None,
        "t_first_sync_response_s": None,
        "decrypt_warning_count": 0,
        "gpus": [],
        "runtime_backends": [],
        "encoders": [],
        "nvenc_screenshare_publish_lines": [],
    }
    log_lines: List[str] = []

    def reader_loop() -> None:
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
                if "starting native Sliding Sync" in clean:
                    if parsed["t_sliding_sync_start_s"] is None:
                        parsed["t_sliding_sync_start_s"] = round(elapsed, 3)
                if (
                    "handle_response" in clean
                    or "room list ready" in clean.lower()
                    or "initial sliding sync" in clean.lower()
                ):
                    if parsed["t_first_sync_response_s"] is None:
                        parsed["t_first_sync_response_s"] = round(elapsed, 3)
                if "Failed to decrypt a room event" in clean:
                    parsed["decrypt_warning_count"] += 1
                if "Publishing LiveKit screenshare video track" in clean and "backend=Nvenc" in clean:
                    parsed["nvenc_screenshare_publish_lines"].append(redacted)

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

    def sample_window(duration_s: float, phase: str) -> None:
        end_at = time.monotonic() + max(0.0, duration_s)
        while time.monotonic() < end_at:
            if proc.poll() is not None:
                break
            collect_sample(phase)
            time.sleep(0.5)

    sample_window(args.idle_secs, "idle")

    if args.interactive_call_secs > 0 and proc.poll() is None:
        print(
            f"\n[audit] INTERACTIVE WINDOW ({args.interactive_call_secs:.0f}s): "
            "Join a voice channel and toggle screenshare in Ratrix now..."
        )
        sample_window(args.interactive_call_secs, "interactive_call")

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
        parsed_snapshot = dict(parsed)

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

    def max_metric(key: str) -> Optional[float]:
        vals = [s[key] for s in samples if s[key] is not None]
        return round(max(vals), 2) if vals else None

    def mean_metric(key: str) -> Optional[float]:
        vals = [s[key] for s in samples if s[key] is not None]
        return round(statistics.mean(vals), 2) if vals else None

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
        "hw_capabilities_logged",
        parsed_snapshot["t_hw_caps_s"] is not None,
        f"t={parsed_snapshot['t_hw_caps_s']}s, gpus={parsed_snapshot['gpus']}",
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

    report = {
        "timestamp": ts_label,
        "binary": str(bin_path),
        "out_dir": str(out_dir),
        "exit_code": exit_code,
        "milestones": parsed_snapshot,
        "summary": {
            "sample_count": len(samples),
            "peak_rss_mb": max_metric("rss_mb"),
            "avg_cpu_pct": mean_metric("cpu_pct"),
            "peak_cpu_pct": max_metric("cpu_pct"),
            "peak_threads": max_metric("threads"),
            "peak_open_fds": max_metric("open_fds"),
            "peak_gpu_enc_pct": max_metric("gpu_enc_pct"),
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
    print(f"Artifacts : {out_dir}")
    print(f"Samples   : {len(samples)} (0.5s interval)")
    print(
        f"Sync      : start={fmt_secs(parsed_snapshot['t_sliding_sync_start_s'])}, "
        f"first_resp={fmt_secs(parsed_snapshot['t_first_sync_response_s'])}, "
        f"decrypt_warns={parsed_snapshot['decrypt_warning_count']}"
    )
    print(
        f"Resources : peak_rss={report['summary']['peak_rss_mb']} MB, "
        f"avg_cpu={report['summary']['avg_cpu_pct']}%, "
        f"peak_threads={report['summary']['peak_threads']}, "
        f"peak_fds={report['summary']['peak_open_fds']}"
    )
    print(
        f"GPU/VRAM  : peak_enc={report['summary']['peak_gpu_enc_pct']}%, "
        f"peak_dec={report['summary']['peak_gpu_dec_pct']}%, "
        f"vram_delta={vram_delta_mb} MB"
    )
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
