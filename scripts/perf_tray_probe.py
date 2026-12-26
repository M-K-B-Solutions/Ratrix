#!/usr/bin/env python3
"""Close-to-tray resource benchmark & comparison harness for Ratrix.

Complements scripts/perf_baseline.py (keeping its 11-phase --compare schema untouched)
by measuring RSS, Private_Dirty, heap, anon, VRAM, threads, FDs, NVIDIA dev FDs, and CPU
across the close-to-tray lifecycle:
  1. open_idle
  2. tray_idle
  3. restored_idle
  4. open_in_call_watching (optional, skippable)
  5. tray_in_call (optional, skippable)
  6. restored_in_call (optional, skippable)
"""

from __future__ import annotations

import argparse
import dataclasses
import datetime as dt
import json
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

_SCRIPT_DIR = str(Path(__file__).resolve().parent)
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

import perf_baseline as pb  # noqa: E402


SCHEMA_VERSION = 1
DEFAULT_OUTPUT_DIR = "docs/perf/baselines"
DEFAULT_SAMPLE_SECONDS = 10.0
DEFAULT_SAMPLE_INTERVAL = 0.5
DEFAULT_SETTLE_SECONDS = 5.0


@dataclasses.dataclass(frozen=True)
class TrayPhaseSpec:
    index: int
    name: str
    title: str
    instruction: str
    settle_before_sample: bool = False
    optional: bool = False


TRAY_PHASES: Tuple[TrayPhaseSpec, ...] = (
    TrayPhaseSpec(
        1,
        "open_idle",
        "Logged-in window open (idle)",
        "Sign in and wait for sync to finish on the main window. Leave idle.",
    ),
    TrayPhaseSpec(
        2,
        "tray_idle",
        "Closed to tray (idle)",
        "Close the main window to the system tray (X button), then press Enter.",
        settle_before_sample=True,
    ),
    TrayPhaseSpec(
        3,
        "restored_idle",
        "Restored from tray (idle)",
        "Reopen Ratrix from the tray icon and verify the UI renders cleanly.",
        settle_before_sample=True,
    ),
    TrayPhaseSpec(
        4,
        "open_in_call_watching",
        "In E2EE call watching stream (optional)",
        "Join an E2EE call (ideally watching a remote stream). Press Enter or [s] to skip.",
        optional=True,
    ),
    TrayPhaseSpec(
        5,
        "tray_in_call",
        "Closed to tray during active call",
        "Close the main window to tray while keeping the call active. Confirm audio continues.",
        settle_before_sample=True,
        optional=True,
    ),
    TrayPhaseSpec(
        6,
        "restored_in_call",
        "Restored from tray during active call",
        "Reopen Ratrix from tray and confirm call + video resume cleanly.",
        settle_before_sample=True,
        optional=True,
    ),
)

_COMPARE_METRICS: Tuple[Tuple[str, str, str, str], ...] = (
    ("rss_mb", "avg", "RSS avg", "MB"),
    ("private_dirty_mb", "end", "PrivDirty", "MB"),
    ("heap_mb", "end", "Heap", "MB"),
    ("anon_mb", "end", "Anon", "MB"),
    ("vram_mb", "end", "VRAM", "MB"),
    ("threads", "end", "Threads", ""),
    ("fds_total", "end", "FDs", ""),
    ("nvidia_dev_fds", "end", "NV FDs", ""),
    ("cpu_pct", "avg", "CPU avg", "%"),
)


def _has_vram_telemetry(*phase_maps: Dict[str, Any]) -> bool:
    for phases in phase_maps:
        if not isinstance(phases, dict):
            continue
        for phase in phases.values():
            if not isinstance(phase, dict):
                continue
            if phase.get("vram_source") is not None:
                return True
            bucket = phase.get("vram_mb")
            if isinstance(bucket, dict):
                if any(isinstance(bucket.get(k), (int, float)) for k in ("end", "avg", "max")):
                    return True
            elif isinstance(bucket, (int, float)):
                return True
    return False


def _metric_val(
    phase: Optional[Dict[str, Any]],
    key: str,
    stat: str,
    *,
    missing_vram_is_zero: bool = False,
) -> Optional[float]:
    if not isinstance(phase, dict):
        return None
    bucket = phase.get(key)
    if isinstance(bucket, dict):
        val = bucket.get(stat)
        if val is None:
            val = bucket.get("end")
        if isinstance(val, (int, float)):
            return float(val)
    elif isinstance(bucket, (int, float)):
        return float(bucket)
    if key in ("private_dirty_mb", "heap_mb", "anon_mb"):
        smaps = phase.get("smaps") or {}
        val = smaps.get(key)
        return float(val) if isinstance(val, (int, float)) else None
    if key == "nvidia_dev_fds":
        fds = phase.get("fds") or {}
        val = fds.get(key)
        return float(val) if isinstance(val, (int, float)) else None
    if key == "vram_mb" and missing_vram_is_zero and phase.get("vram_source") is None:
        return 0.0
    return None


def compute_tray_deltas(phases: Dict[str, Any]) -> Dict[str, Dict[str, Optional[float]]]:
    has_vram = _has_vram_telemetry(phases)
    pairs = (
        ("tray_idle_vs_open_idle", "open_idle", "tray_idle"),
        ("restored_idle_vs_open_idle", "open_idle", "restored_idle"),
        ("tray_in_call_vs_open_in_call", "open_in_call_watching", "tray_in_call"),
        ("restored_in_call_vs_open_in_call", "open_in_call_watching", "restored_in_call"),
    )
    out: Dict[str, Dict[str, Optional[float]]] = {}
    for label, base_name, cur_name in pairs:
        base_p = phases.get(base_name)
        cur_p = phases.get(cur_name)
        if not isinstance(base_p, dict) or not isinstance(cur_p, dict):
            continue
        deltas: Dict[str, Optional[float]] = {}
        for key, stat, _, _ in _COMPARE_METRICS:
            b = _metric_val(base_p, key, stat, missing_vram_is_zero=has_vram)
            c = _metric_val(cur_p, key, stat, missing_vram_is_zero=has_vram)
            deltas[key] = pb._sub_opt(b, c)
        out[label] = deltas
    return out


def compare_tray_reports(base: Dict[str, Any], candidate: Dict[str, Any]) -> Dict[str, Any]:
    base_phases = base.get("phases") or {}
    cand_phases = candidate.get("phases") or {}
    has_vram = _has_vram_telemetry(base_phases, cand_phases)
    rows: List[Dict[str, Any]] = []
    for spec in TRAY_PHASES:
        bp = base_phases.get(spec.name)
        cp = cand_phases.get(spec.name)
        if not isinstance(bp, dict) or not isinstance(cp, dict):
            continue
        metrics: List[Dict[str, Any]] = []
        for key, stat, label, unit in _COMPARE_METRICS:
            b = _metric_val(bp, key, stat, missing_vram_is_zero=has_vram)
            c = _metric_val(cp, key, stat, missing_vram_is_zero=has_vram)
            delta = pb._sub_opt(b, c)
            pct = round((delta / b) * 100.0, 1) if (b is not None and c is not None and b > 0) else None
            metrics.append({
                "key": key,
                "label": label,
                "unit": unit,
                "base": b,
                "candidate": c,
                "delta": delta,
                "pct": pct,
            })
        rows.append({"phase": spec.name, "title": spec.title, "metrics": metrics})
    return {
        "base_version": base.get("version"),
        "candidate_version": candidate.get("version"),
        "phases": rows,
    }


def _fmt_val(value: Optional[float], unit: str) -> str:
    if value is None:
        return "N/A"
    if unit == "":
        return str(int(round(value)))
    return f"{value:.2f} {unit}" if unit == "%" else f"{value:.1f} {unit}"


def _fmt_delta(delta: Optional[float], unit: str, pct: Optional[float] = None) -> str:
    if delta is None:
        return "N/A"
    sign = "+" if delta > 0 else ""
    if unit == "":
        base = f"{sign}{int(round(delta))}"
    elif unit == "%":
        base = f"{sign}{delta:.2f} pp"
    else:
        base = f"{sign}{delta:.1f} {unit}"
    if pct is not None:
        p_sign = "+" if pct > 0 else ""
        return f"{base} ({p_sign}{pct:.1f}%)"
    return base


def format_tray_report_markdown(
    report: Dict[str, Any],
    comparison: Optional[Dict[str, Any]] = None,
) -> str:
    prov = report.get("provenance") or {}
    lines: List[str] = [
        f"# Ratrix Close-to-Tray Report — `{report.get('version', 'unknown')}`",
        "",
        f"- **Captured:** `{report.get('captured_at', '')}`",
        f"- **Git commit:** `{prov.get('git_commit') or 'unknown'}`",
        f"- **OS / CPU / GPU:** {prov.get('os') or 'unknown'} / {prov.get('cpu') or 'unknown'} / {prov.get('gpu') or 'unknown'}",
        "",
        "## Phase Summary",
        "",
        "| Phase | RSS avg | PrivDirty | Heap | Anon | VRAM | Threads | FDs | NV FDs | CPU avg |",
        "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
    ]
    phases = report.get("phases") or {}
    has_vram = _has_vram_telemetry(phases)
    for spec in TRAY_PHASES:
        p = phases.get(spec.name)
        if not isinstance(p, dict):
            continue
        vals = [
            _fmt_val(_metric_val(p, k, s, missing_vram_is_zero=has_vram), u)
            for k, s, _, u in _COMPARE_METRICS
        ]
        lines.append(f"| `{spec.name}` | " + " | ".join(vals) + " |")

    deltas = report.get("deltas") or {}
    if deltas:
        lines.extend([
            "",
            "## Within-Run Tray Deltas (negative = freed)",
            "",
            "| Transition | RSS avg | PrivDirty | Heap | Anon | VRAM | Threads | FDs | NV FDs | CPU avg |",
            "|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|",
        ])
        for label, d in deltas.items():
            vals = [_fmt_delta(d.get(k), u) for k, _, _, u in _COMPARE_METRICS]
            lines.append(f"| `{label}` | " + " | ".join(vals) + " |")

    if comparison and comparison.get("phases"):
        lines.extend([
            "",
            f"## Comparison: `{comparison.get('base_version')}` → `{comparison.get('candidate_version')}`",
            "",
        ])
        for phase_diff in comparison["phases"]:
            lines.extend([
                f"### `{phase_diff['phase']}` — {phase_diff['title']}",
                "",
                "| Metric | Base | Candidate | Delta |",
                "|---|---:|---:|---:|",
            ])
            for m in phase_diff["metrics"]:
                lines.append(
                    f"| {m['label']} | {_fmt_val(m['base'], m['unit'])} | "
                    f"{_fmt_val(m['candidate'], m['unit'])} | "
                    f"{_fmt_delta(m['delta'], m['unit'], m['pct'])} |"
                )
            lines.append("")
    return "\n".join(lines).rstrip() + "\n"


def _capture_tray_phase(
    spec: TrayPhaseSpec,
    pid: int,
    proc: Optional[subprocess.Popen[bytes]],
    sample_seconds: float,
    sample_interval: float,
    settle_seconds: float,
    has_nvidia_smi: bool,
) -> Optional[Dict[str, Any]]:
    print(f"\n[{spec.index}/{len(TRAY_PHASES)}] {spec.name} — {spec.title}")
    print(f"  Action: {spec.instruction}")
    prompt = "  Press [Enter] when ready, or [s] + Enter to skip > " if spec.optional else "  Press [Enter] when ready > "
    answer = input(prompt).strip().lower()
    if spec.optional and answer == "s":
        print(f"  Skipped '{spec.name}'.")
        return None
    pb_spec = pb.PhaseSpec(
        spec.index,
        spec.name,
        spec.title,
        spec.instruction,
        settle_before_sample=spec.settle_before_sample,
    )
    return pb.capture_sampling_phase(
        pb_spec,
        pid,
        proc,
        sample_seconds=sample_seconds,
        sample_interval=sample_interval,
        settle_seconds=settle_seconds,
        has_nvidia_smi=has_nvidia_smi,
        wait_for_ready=False,
    )


def build_arg_parser() -> argparse.ArgumentParser:
    p = argparse.ArgumentParser(description="Measure Ratrix close-to-tray resource lifecycle.")
    p.add_argument("--launch", type=Path, help="Path to ratrix binary to launch.")
    p.add_argument("--pid", type=int, help="Attach to an already-running ratrix PID.")
    p.add_argument("--version", default=None, help="Label for this capture (e.g. v0.4.8-opt-tray).")
    p.add_argument("--output-dir", type=Path, default=Path(DEFAULT_OUTPUT_DIR))
    p.add_argument("--sample-seconds", type=float, default=DEFAULT_SAMPLE_SECONDS)
    p.add_argument("--sample-interval", type=float, default=DEFAULT_SAMPLE_INTERVAL)
    p.add_argument("--settle-seconds", type=float, default=DEFAULT_SETTLE_SECONDS)
    p.add_argument("--compare", type=Path, default=None, help="Baseline tray JSON to compare against.")
    p.add_argument(
        "--compare-only",
        nargs=2,
        metavar=("BASE_JSON", "CANDIDATE_JSON"),
        type=Path,
        default=None,
        help="Render a comparison markdown report from two saved tray JSON files without capturing.",
    )
    p.add_argument("--local-stack", action="store_true", help="Start disposable local Matrix + LiveKit stack.")
    p.add_argument("--self-test", action="store_true", help="Run offline deterministic self-tests.")
    p.add_argument("extra_args", nargs="*", help="Extra args passed to the launched binary.")
    return p


def run_self_test() -> int:
    import io
    import tempfile
    from contextlib import redirect_stdout

    checks: List[Tuple[str, bool]] = []

    def check(name: str, ok: bool) -> None:
        checks.append((name, bool(ok)))
        if not ok:
            print(f"[perf_tray_probe --self-test] FAIL: {name}", file=sys.stderr)

    def mk_phase(
        rss: float,
        pd: float,
        heap: float,
        anon: float,
        vram: Optional[float],
        vram_source: Optional[str],
        threads: int,
        fds: int,
        nv_fds: int,
        cpu: float,
    ) -> Dict[str, Any]:
        return {
            "rss_mb": {"avg": rss, "max": rss, "end": rss},
            "private_dirty_mb": {"avg": pd, "max": pd, "end": pd},
            "heap_mb": {"end": heap},
            "anon_mb": {"end": anon},
            "vram_mb": {"avg": vram, "max": vram, "end": vram},
            "vram_source": vram_source,
            "threads": {"avg": threads, "max": threads, "end": threads},
            "fds_total": {"max": fds, "end": fds},
            "nvidia_dev_fds": {"end": nv_fds},
            "cpu_pct": {"avg": cpu, "max": cpu},
        }

    base = {
        "version": "base",
        "captured_at": "2026-01-01T00:00:00+00:00",
        "provenance": {"git_commit": "aaa", "os": "Linux", "cpu": "CPU", "gpu": "GPU"},
        "phases": {
            "open_idle": mk_phase(200.0, 50.0, 20.0, 19.0, 62.0, "compute-apps", 23, 104, 30, 0.0),
            "tray_idle": mk_phase(200.0, 50.0, 20.0, 19.0, 22.0, "compute-apps", 23, 97, 23, 0.0),
        },
    }
    cand = {
        "version": "opt",
        "captured_at": "2026-01-01T01:00:00+00:00",
        "provenance": {"git_commit": "bbb", "os": "Linux", "cpu": "CPU", "gpu": "GPU"},
        "phases": {
            "open_idle": mk_phase(200.0, 50.0, 19.0, 19.0, 62.0, "compute-apps", 23, 104, 30, 0.0),
            "tray_idle": mk_phase(72.0, 14.0, 6.5, 4.0, None, None, 21, 68, 0, 0.1),
        },
    }
    cand["deltas"] = compute_tray_deltas(cand["phases"])
    check("top-level delta vram zeroed", cand["deltas"]["tray_idle_vs_open_idle"]["vram_mb"] == -62.0)
    check("top-level delta nv_fds", cand["deltas"]["tray_idle_vs_open_idle"]["nvidia_dev_fds"] == -30.0)
    comp = compare_tray_reports(base, cand)
    tray_row = next(p for p in comp["phases"] if p["phase"] == "tray_idle")
    vram_m = next(m for m in tray_row["metrics"] if m["key"] == "vram_mb")
    check("compare vram -100%", vram_m["candidate"] == 0.0 and vram_m["delta"] == -22.0 and vram_m["pct"] == -100.0)
    md = format_tray_report_markdown(cand, comparison=comp)
    check("markdown has no N/A with gpu telemetry", "N/A" not in md)

    legacy = {"smaps": {"private_dirty_mb": 12.0, "heap_mb": 4.0, "anon_mb": 3.0}, "fds": {"nvidia_dev_fds": 2}}
    check("legacy smaps heap fallback", _metric_val(legacy, "heap_mb", "end") == 4.0)
    check("legacy fds fallback", _metric_val(legacy, "nvidia_dev_fds", "end") == 2.0)

    no_gpu = {
        "version": "nogpu",
        "captured_at": "2026-01-01T00:00:00+00:00",
        "provenance": {"git_commit": "ccc", "os": "Linux", "cpu": "CPU", "gpu": "None"},
        "phases": {
            "open_idle": mk_phase(150.0, 40.0, 15.0, 15.0, None, None, 20, 80, 0, 0.0),
            "tray_idle": mk_phase(100.0, 25.0, 10.0, 10.0, None, None, 18, 60, 0, 0.0),
        },
    }
    no_gpu["deltas"] = compute_tray_deltas(no_gpu["phases"])
    check("no-gpu keeps vram None", no_gpu["deltas"]["tray_idle_vs_open_idle"]["vram_mb"] is None)
    check("no-gpu markdown prints N/A", "N/A" in format_tray_report_markdown(no_gpu))

    with tempfile.TemporaryDirectory() as tmp:
        bp = Path(tmp) / "base.tray.json"
        cp = Path(tmp) / "opt.tray.json"
        bp.write_text(json.dumps(base), encoding="utf-8")
        cp.write_text(json.dumps(cand), encoding="utf-8")
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = main(["--compare-only", str(bp), str(cp)])
        check("--compare-only exits 0", rc == 0)
        check("--compare-only renders comparison", "Comparison: `base` → `opt`" in buf.getvalue())

    passed = sum(1 for _, ok in checks if ok)
    total = len(checks)
    print(f"[perf_tray_probe --self-test] {passed}/{total} checks passed")
    return 0 if passed == total else 1


def main(argv: Optional[Sequence[str]] = None) -> int:
    args = build_arg_parser().parse_args(argv)
    if args.self_test:
        return run_self_test()
    if args.compare_only is not None:
        base_path, cand_path = args.compare_only
        base_report = json.loads(base_path.read_text(encoding="utf-8"))
        cand_report = json.loads(cand_path.read_text(encoding="utf-8"))
        cand_report["deltas"] = compute_tray_deltas(cand_report.get("phases") or {})
        comparison = compare_tray_reports(base_report, cand_report)
        print(format_tray_report_markdown(cand_report, comparison=comparison), end="")
        return 0
    if bool(args.launch) == bool(args.pid):
        print("Error: specify exactly one of --launch or --pid.", file=sys.stderr)
        return 2

    version = args.version or pb.resolve_default_version()
    has_nvidia_smi = shutil.which("nvidia-smi") is not None
    stack = None
    proc: Optional[subprocess.Popen[bytes]] = None
    temp_xdg: Optional[Path] = None
    primary_store: Optional[str] = None
    phases: Dict[str, Any] = {}
    try:
        binary_path: Optional[Path] = args.launch.resolve() if args.launch else None
        if args.launch:
            temp_xdg, xdg_env = pb.create_isolated_xdg_dir("ratrix-tray-xdg-")
            primary_store = str(Path(xdg_env["XDG_DATA_HOME"]) / "ratrix" / "session")
            proc, binary_path = pb._launch_binary(
                str(args.launch),
                primary_store,
                args.extra_args,
                env_override=xdg_env,
            )
            pid = proc.pid
            print(f"Launched {binary_path} (pid={pid})")
        else:
            pid = int(args.pid)
            binary_path = pb._resolve_pid_binary(pid)

        if args.local_stack:
            stack = pb.build_local_test_stack()
            stack.start()
            print(pb.format_local_stack_banner(stack, primary_store_dir=primary_store))

        skip_remaining_call = False
        for spec in TRAY_PHASES:
            if spec.optional and skip_remaining_call:
                continue
            result = _capture_tray_phase(
                spec,
                pid,
                proc,
                sample_seconds=args.sample_seconds,
                sample_interval=args.sample_interval,
                settle_seconds=args.settle_seconds,
                has_nvidia_smi=has_nvidia_smi,
            )
            if result is None:
                if spec.name == "open_in_call_watching":
                    skip_remaining_call = True
                continue
            phases[spec.name] = result

        provenance = pb.collect_provenance(
            version=version,
            binary_path=binary_path,
            attach_mode=bool(args.pid),
            extra_args=args.extra_args,
            local_stack=bool(args.local_stack),
        )
        report: Dict[str, Any] = {
            "schema_version": SCHEMA_VERSION,
            "kind": "close_to_tray",
            "version": version,
            "captured_at": dt.datetime.now(dt.timezone.utc).isoformat(),
            "provenance": provenance,
            "phases": phases,
            "deltas": compute_tray_deltas(phases),
        }
        comparison = None
        if args.compare:
            base_report = json.loads(args.compare.read_text(encoding="utf-8"))
            comparison = compare_tray_reports(base_report, report)

        args.output_dir.mkdir(parents=True, exist_ok=True)
        slug = pb.sanitize_filename_label(version)
        json_path = args.output_dir / f"{slug}.tray.json"
        md_path = args.output_dir / f"{slug}.tray.md"
        json_path.write_text(pb.serialize_report(report), encoding="utf-8")
        md_text = format_tray_report_markdown(report, comparison=comparison)
        md_path.write_text(md_text, encoding="utf-8")
        print(f"\nSaved tray report:\n  JSON: {json_path}\n  MD  : {md_path}")
        if comparison is not None:
            print("\n" + md_text)
        return 0
    except KeyboardInterrupt:
        print("\nAborted by user interrupt; cleaning up.", file=sys.stderr)
        return 130
    finally:
        if proc is not None and proc.poll() is None:
            pb.stop_process_gracefully(proc, label="ratrix")
        if stack is not None:
            stack.teardown()
        if temp_xdg is not None:
            shutil.rmtree(temp_xdg, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
