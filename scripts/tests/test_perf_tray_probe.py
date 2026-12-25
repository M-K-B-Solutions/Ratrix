"""Unit tests for scripts/perf_tray_probe.py."""

from __future__ import annotations

import io
import json
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

import perf_tray_probe as tray  # noqa: E402


def _make_phase(
    rss: float,
    priv_dirty: float,
    heap: float,
    anon: float,
    vram: float,
    threads: int,
    fds: int,
    nv_fds: int,
    cpu: float,
) -> dict:
    return {
        "rss_mb": {"avg": rss, "max": rss, "end": rss},
        "smaps": {
            "private_dirty_mb": priv_dirty,
            "heap_mb": heap,
            "anon_mb": anon,
        },
        "vram_mb": {"avg": vram, "max": vram, "end": vram},
        "threads": {"avg": threads, "max": threads, "end": threads},
        "fds_total": {"avg": fds, "max": fds, "end": fds},
        "fds": {"nvidia_dev_fds": nv_fds},
        "cpu_pct": {"avg": cpu, "max": cpu, "end": cpu},
    }


def _make_baseline_phase(
    rss: float,
    priv_dirty: float,
    heap: float,
    anon: float,
    vram: float,
    threads: int,
    fds: int,
    nv_fds: int,
    cpu: float,
) -> dict:
    return {
        "rss_mb": {"avg": rss, "max": rss, "end": rss},
        "private_dirty_mb": {"avg": priv_dirty, "max": priv_dirty, "end": priv_dirty},
        "heap_mb": {"end": heap},
        "anon_mb": {"end": anon},
        "vram_mb": {"avg": vram, "max": vram, "end": vram},
        "threads": {"avg": threads, "max": threads, "end": threads},
        "fds_total": {"max": fds, "end": fds},
        "nvidia_dev_fds": {"end": nv_fds},
        "cpu_pct": {"avg": cpu, "max": cpu},
    }


class TestPerfTrayProbe(unittest.TestCase):
    def test_compute_tray_deltas(self) -> None:
        phases = {
            "open_idle": _make_phase(200.0, 52.0, 19.0, 20.0, 62.0, 24, 80, 30, 0.5),
            "tray_idle": _make_phase(120.0, 30.0, 12.0, 14.0, 0.0, 16, 42, 0, 0.1),
            "restored_idle": _make_phase(202.0, 53.0, 19.5, 20.5, 62.0, 24, 80, 30, 0.5),
        }
        deltas = tray.compute_tray_deltas(phases)
        self.assertIn("tray_idle_vs_open_idle", deltas)
        self.assertEqual(deltas["tray_idle_vs_open_idle"]["vram_mb"], -62.0)
        self.assertEqual(deltas["tray_idle_vs_open_idle"]["nvidia_dev_fds"], -30.0)
        self.assertEqual(deltas["tray_idle_vs_open_idle"]["rss_mb"], -80.0)
        self.assertNotIn("tray_in_call_vs_open_in_call", deltas)

    def test_compare_and_render_markdown(self) -> None:
        base = {
            "version": "v0.4.8-base",
            "captured_at": "2026-12-25T12:00:00+00:00",
            "provenance": {"git_commit": "aaa", "os": "Linux", "cpu": "Ryzen", "gpu": "RTX"},
            "phases": {
                "open_idle": _make_phase(200.0, 52.0, 19.0, 20.0, 62.0, 24, 80, 30, 0.5),
                "tray_idle": _make_phase(195.0, 50.0, 18.0, 19.0, 62.0, 24, 78, 30, 0.4),
            },
        }
        cand = {
            "version": "v0.4.8-opt",
            "captured_at": "2026-12-25T13:00:00+00:00",
            "provenance": {"git_commit": "bbb", "os": "Linux", "cpu": "Ryzen", "gpu": "RTX"},
            "phases": {
                "open_idle": _make_phase(190.0, 48.0, 18.0, 18.0, 60.0, 24, 78, 30, 0.4),
                "tray_idle": _make_phase(115.0, 28.0, 11.0, 13.0, 0.0, 16, 40, 0, 0.1),
            },
            "deltas": {},
        }
        cand["deltas"] = tray.compute_tray_deltas(cand["phases"])
        comp = tray.compare_tray_reports(base, cand)
        self.assertEqual(len(comp["phases"]), 2)
        tray_row = comp["phases"][1]
        vram_metric = next(m for m in tray_row["metrics"] if m["key"] == "vram_mb")
        self.assertEqual(vram_metric["delta"], -62.0)
        self.assertEqual(vram_metric["pct"], -100.0)

        md = tray.format_tray_report_markdown(cand, comparison=comp)
        self.assertIn("Comparison: `v0.4.8-base` → `v0.4.8-opt`", md)
        self.assertIn("-62.0 MB (-100.0%)", md)
        self.assertIn("tray_idle_vs_open_idle", md)

    def test_baseline_top_level_schema_renders_no_na(self) -> None:
        report = {
            "version": "v0.4.8-base",
            "captured_at": "2026-12-25T18:53:04+00:00",
            "provenance": {"git_commit": "abc", "os": "Linux", "cpu": "Ryzen", "gpu": "RTX"},
            "phases": {
                "open_idle": _make_baseline_phase(201.9, 51.98, 20.1, 19.38, 62.0, 23, 104, 30, 0.0),
                "tray_idle": _make_baseline_phase(190.2, 45.4, 15.2, 16.8, 0.0, 20, 88, 0, 0.0),
            },
        }
        report["deltas"] = tray.compute_tray_deltas(report["phases"])
        self.assertEqual(report["deltas"]["tray_idle_vs_open_idle"]["heap_mb"], -4.9)
        self.assertEqual(report["deltas"]["tray_idle_vs_open_idle"]["anon_mb"], -2.58)
        self.assertEqual(report["deltas"]["tray_idle_vs_open_idle"]["nvidia_dev_fds"], -30.0)
        md = tray.format_tray_report_markdown(report)
        self.assertNotIn("N/A", md)
        self.assertIn("| `open_idle` | 201.9 MB | 52.0 MB | 20.1 MB | 19.4 MB | 62.0 MB | 23 | 104 | 30 | 0.00 % |", md)

    def test_compare_only_mode(self) -> None:
        base = {
            "version": "v0.4.8-base",
            "captured_at": "2026-12-25T12:00:00+00:00",
            "provenance": {"git_commit": "aaa", "os": "Linux", "cpu": "Ryzen", "gpu": "RTX"},
            "phases": {
                "open_idle": _make_baseline_phase(201.9, 52.0, 20.1, 19.4, 62.0, 23, 104, 30, 0.0),
                "tray_idle": _make_baseline_phase(202.1, 52.0, 20.1, 19.4, 22.0, 23, 97, 23, 0.0),
            },
        }
        cand = {
            "version": "v0.4.8-opt",
            "captured_at": "2026-12-25T13:00:00+00:00",
            "provenance": {"git_commit": "bbb", "os": "Linux", "cpu": "Ryzen", "gpu": "RTX"},
            "phases": {
                "open_idle": _make_baseline_phase(195.0, 49.0, 19.0, 18.0, 62.0, 23, 104, 30, 0.0),
                "tray_idle": _make_baseline_phase(150.0, 35.0, 14.0, 15.0, 0.0, 19, 60, 0, 0.0),
            },
        }
        with tempfile.TemporaryDirectory() as tmp:
            base_path = Path(tmp) / "base.tray.json"
            cand_path = Path(tmp) / "cand.tray.json"
            base_path.write_text(json.dumps(base), encoding="utf-8")
            cand_path.write_text(json.dumps(cand), encoding="utf-8")
            buf = io.StringIO()
            with redirect_stdout(buf):
                rc = tray.main(["--compare-only", str(base_path), str(cand_path)])
            self.assertEqual(rc, 0)
            out = buf.getvalue()
            self.assertNotIn("N/A", out)
            self.assertIn("Comparison: `v0.4.8-base` → `v0.4.8-opt`", out)
            self.assertIn("| NV FDs | 23 | 0 | -23 (-100.0%) |", out)
            self.assertIn("| VRAM | 22.0 MB | 0.0 MB | -22.0 MB (-100.0%) |", out)

    def test_missing_vram_treated_as_zero_when_telemetry_present(self) -> None:
        base = {
            "version": "v0.4.8-base",
            "captured_at": "2026-12-25T12:00:00+00:00",
            "provenance": {"git_commit": "aaa", "os": "Linux", "cpu": "Ryzen", "gpu": "RTX"},
            "phases": {
                "open_idle": {
                    **_make_baseline_phase(201.9, 52.0, 20.1, 19.4, 62.0, 23, 104, 30, 0.0),
                    "vram_source": "compute-apps",
                },
                "tray_idle": {
                    **_make_baseline_phase(202.1, 52.0, 20.1, 19.4, 22.0, 23, 97, 23, 0.0),
                    "vram_source": "compute-apps",
                },
            },
        }
        cand = {
            "version": "v0.4.8-opt",
            "captured_at": "2026-12-25T13:00:00+00:00",
            "provenance": {"git_commit": "bbb", "os": "Linux", "cpu": "Ryzen", "gpu": "RTX"},
            "phases": {
                "open_idle": {
                    **_make_baseline_phase(204.6, 51.4, 19.7, 19.7, 62.0, 23, 106, 30, 0.0),
                    "vram_source": "compute-apps",
                },
                "tray_idle": {
                    **_make_baseline_phase(72.2, 14.3, 6.6, 3.9, 0.0, 21, 68, 0, 0.1),
                    "vram_mb": {"avg": None, "max": None, "end": None},
                    "vram_source": None,
                },
            },
        }
        cand["deltas"] = tray.compute_tray_deltas(cand["phases"])
        self.assertEqual(cand["deltas"]["tray_idle_vs_open_idle"]["vram_mb"], -62.0)
        comp = tray.compare_tray_reports(base, cand)
        tray_row = next(p for p in comp["phases"] if p["phase"] == "tray_idle")
        vram_metric = next(m for m in tray_row["metrics"] if m["key"] == "vram_mb")
        self.assertEqual(vram_metric["candidate"], 0.0)
        self.assertEqual(vram_metric["delta"], -22.0)
        self.assertEqual(vram_metric["pct"], -100.0)
        md = tray.format_tray_report_markdown(cand, comparison=comp)
        self.assertNotIn("N/A", md)
        self.assertIn("| `tray_idle` | 72.2 MB | 14.3 MB | 6.6 MB | 3.9 MB | 0.0 MB |", md)
        self.assertIn("| VRAM | 22.0 MB | 0.0 MB | -22.0 MB (-100.0%) |", md)

    def test_missing_vram_stays_na_without_telemetry(self) -> None:
        base_phase = _make_baseline_phase(200.0, 50.0, 18.0, 18.0, 0.0, 20, 80, 0, 0.0)
        base_phase["vram_mb"] = {"avg": None, "max": None, "end": None}
        base_phase["vram_source"] = None
        cand_phase = _make_baseline_phase(120.0, 30.0, 12.0, 12.0, 0.0, 18, 60, 0, 0.0)
        cand_phase["vram_mb"] = {"avg": None, "max": None, "end": None}
        cand_phase["vram_source"] = None
        report = {
            "version": "no-gpu",
            "captured_at": "2026-12-25T13:00:00+00:00",
            "provenance": {"git_commit": "ccc", "os": "Linux", "cpu": "CPU", "gpu": "None"},
            "phases": {"open_idle": base_phase, "tray_idle": cand_phase},
        }
        report["deltas"] = tray.compute_tray_deltas(report["phases"])
        self.assertIsNone(report["deltas"]["tray_idle_vs_open_idle"]["vram_mb"])
        comp = tray.compare_tray_reports(report, report)
        md = tray.format_tray_report_markdown(report, comparison=comp)
        self.assertIn("| `tray_idle` | 120.0 MB | 30.0 MB | 12.0 MB | 12.0 MB | N/A |", md)

    def test_main_local_stack_calls_start_and_teardown(self) -> None:
        events: list[str] = []

        class _FakeStack:
            homeserver_url = "http://127.0.0.1:8008"
            livekit_url = "ws://127.0.0.1:7880"
            jwt_service_url = "http://127.0.0.1:8088"
            runtime = "fake"
            accounts = {
                "alice": {
                    "username": "alice",
                    "password": "pw1",
                    "user_id": "@alice:localhost",
                },
                "bob": {
                    "username": "bob",
                    "password": "pw2",
                    "user_id": "@bob:localhost",
                },
            }
            rooms = {"encrypted_room_id": "!room:localhost"}

            def start(self) -> None:
                events.append("stack.start")

            def teardown(self) -> None:
                events.append("stack.teardown")

        class _FakeProc:
            pid = 4242

            def poll(self) -> None:
                return None

        fake_stack = _FakeStack()
        fake_proc = _FakeProc()
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "out"
            xdg_root = Path(tmp) / "xdg"
            xdg_data = xdg_root / "data"
            xdg_data.mkdir(parents=True)
            fake_bin = Path(tmp) / "ratrix"
            fake_bin.write_text("#!/bin/sh\n", encoding="utf-8")

            with (
                mock.patch.object(tray.pb, "build_local_test_stack", return_value=fake_stack),
                mock.patch.object(
                    tray.pb,
                    "create_isolated_xdg_dir",
                    return_value=(xdg_root, {"XDG_DATA_HOME": str(xdg_data)}),
                ),
                mock.patch.object(
                    tray.pb, "_launch_binary", return_value=(fake_proc, fake_bin)
                ) as launch_mock,
                mock.patch.object(
                    tray.pb,
                    "stop_process_gracefully",
                    side_effect=lambda *_a, **_kw: events.append("proc.stop"),
                ),
                mock.patch.object(
                    tray,
                    "_capture_tray_phase",
                    return_value=_make_phase(150.0, 40.0, 15.0, 15.0, 0.0, 20, 60, 0, 0.2),
                ),
                mock.patch.object(
                    tray.pb, "collect_provenance", return_value={"git_commit": "abc123"}
                ),
            ):
                rc = tray.main(
                    [
                        "--launch",
                        str(fake_bin),
                        "--version",
                        "test-tray",
                        "--output-dir",
                        str(out_dir),
                        "--local-stack",
                    ]
                )
            self.assertEqual(rc, 0)
            launch_mock.assert_called_once()
            self.assertEqual(events, ["stack.start", "proc.stop", "stack.teardown"])
            self.assertTrue((out_dir / "test-tray.tray.json").is_file())
            self.assertTrue((out_dir / "test-tray.tray.md").is_file())

    def test_self_test_flag(self) -> None:
        buf = io.StringIO()
        with redirect_stdout(buf):
            rc = tray.main(["--self-test"])
        self.assertEqual(rc, 0)
        self.assertIn("[perf_tray_probe --self-test]", buf.getvalue())


if __name__ == "__main__":
    unittest.main()
