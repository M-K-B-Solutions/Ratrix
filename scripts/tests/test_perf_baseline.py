"""Unit tests for scripts/perf_baseline.py (tray phases, backward-compatible compare, and --auto mode)."""

from __future__ import annotations

import contextlib
import io
import json
import sys
import tempfile
import unittest
from pathlib import Path
from typing import Any, Dict, List, Optional, Sequence, Tuple

_SCRIPTS_DIR = str(Path(__file__).resolve().parents[1])
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

import local_test_stack  # noqa: E402
import perf_baseline as pb  # noqa: E402


class _FakeStack:
    def __init__(self, tmp: Path) -> None:
        self.runtime = "kiri"
        self.homeserver_url = "http://127.0.0.1:8008"
        self.livekit_url = "ws://127.0.0.1:7880"
        self.jwt_service_url = "http://127.0.0.1:8088"
        self.started_containers = ["ratrix-test-continuwuity", "ratrix-test-livekit"]
        self.layout = {"manifest_path": tmp / "stack_manifest.json"}
        self.accounts = {
            "alice": {"username": "alice", "password": "pw-alice", "user_id": "@alice:localhost"},
            "bob": {"username": "bob", "password": "pw-bob", "user_id": "@bob:localhost"},
        }
        self.rooms = {"encrypted_room_id": "!enc:localhost"}
        self.started = False
        self.torn_down = False

    def start(self) -> None:
        self.started = True

    def teardown(self) -> None:
        self.torn_down = True


class _FakeProc:
    def __init__(self, pid: int, role: str) -> None:
        self.pid = pid
        self.role = role
        self.returncode: Optional[int] = None
        self.terminated = False
        self.killed = False
        self.waited = False

    def poll(self) -> Optional[int]:
        return self.returncode

    def terminate(self) -> None:
        self.terminated = True
        if self.returncode is None:
            self.returncode = -15

    def kill(self) -> None:
        self.killed = True
        self.returncode = -9

    def wait(self, timeout: Optional[float] = None) -> int:
        self.waited = True
        return 0 if self.returncode is None else self.returncode


def _read_jsonl(path: Path) -> List[Dict[str, Any]]:
    if not path.exists():
        return []
    out: List[Dict[str, Any]] = []
    for line in path.read_text(encoding="utf-8").splitlines():
        line = line.strip()
        if line:
            out.append(json.loads(line))
    return out


class _SimulatedRatrix:
    """In-process responder that reads RATRIX_PERF_CONTROL_FILE and writes RATRIX_PERF_STATE_FILE."""

    def __init__(
        self,
        proc: _FakeProc,
        state_path: Path,
        control_path: Path,
        *,
        drop_first_watch: bool = False,
        freeze_on_cmd: Optional[str] = None,
    ) -> None:
        self.proc = proc
        self.state_path = state_path
        self.control_path = control_path
        self.drop_first_watch = drop_first_watch
        self.freeze_on_cmd = freeze_on_cmd
        self._watch_attempts = 0
        self._cmd_offset = 0
        self.seen_commands: List[Dict[str, Any]] = []
        self.state: Dict[str, Any] = {
            "schema_v": 1,
            "ts_ms": 1,
            "pid": proc.pid,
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
            "remote_audio_published_count": 0,
            "remote_audio_subscribed_count": 0,
            "fullscreen": False,
            "popout_active": False,
            "in_tray": False,
            "shutting_down": False,
        }
        self.emit_state()

    def emit_state(self) -> None:
        self.state["ts_ms"] = int(self.state["ts_ms"]) + 10
        self.state_path.parent.mkdir(parents=True, exist_ok=True)
        with self.state_path.open("a", encoding="utf-8") as fh:
            fh.write(json.dumps(self.state) + "\n")

    def step(self, peer: Optional["_SimulatedRatrix"] = None) -> None:
        if self.proc.poll() is not None:
            return
        if self.control_path.exists():
            raw = self.control_path.read_text(encoding="utf-8")
            new_text = raw[self._cmd_offset :]
            if new_text:
                self._cmd_offset = len(raw)
                for line in new_text.splitlines():
                    line = line.strip()
                    if not line:
                        continue
                    cmd_obj = json.loads(line)
                    self.seen_commands.append(cmd_obj)
                    self._apply_cmd(cmd_obj)

        # Mirror peer's active screenshare into primary's remote_video_published_count.
        if peer is not None and self.state["call"] == "connected":
            peer_sharing = (
                peer.proc.poll() is None
                and peer.state["call"] == "connected"
                and bool(peer.state["local_share_active"])
            )
            desired_pub = 1 if peer_sharing else 0
            if self.state["remote_video_published_count"] != desired_pub:
                self.state["remote_video_published_count"] = desired_pub
                self.state["remote_audio_published_count"] = desired_pub
                if desired_pub == 0:
                    self.state["remote_video_subscribed_count"] = 0
                    self.state["remote_video_attached_count"] = 0
                    self.state["remote_audio_subscribed_count"] = 0
                self.emit_state()

    def _apply_cmd(self, cmd_obj: Dict[str, Any]) -> None:
        cmd = cmd_obj.get("cmd")
        if self.freeze_on_cmd and cmd == self.freeze_on_cmd:
            return
        if cmd == "login":
            self.state["auth"] = "logged_in"
            self.state["sync"] = "syncing"
            self.emit_state()
        elif cmd == "join_call":
            self.state["call"] = "connected"
            self.state["active_room_encrypted"] = True
            self.emit_state()
        elif cmd == "leave_call":
            self.state["call"] = "idle"
            self.state["local_share_active"] = False
            self.state["local_share_res"] = None
            self.state["local_share_fps"] = None
            self.state["remote_video_published_count"] = 0
            self.state["remote_video_subscribed_count"] = 0
            self.state["remote_video_attached_count"] = 0
            self.state["remote_audio_published_count"] = 0
            self.state["remote_audio_subscribed_count"] = 0
            self.emit_state()
        elif cmd == "start_screenshare":
            self.state["local_share_active"] = True
            self.state["local_share_res"] = f"{cmd_obj.get('height', 1080)}p"
            self.state["local_share_fps"] = int(cmd_obj.get("fps", 60))
            self.emit_state()
        elif cmd == "stop_screenshare":
            self.state["local_share_active"] = False
            self.state["local_share_res"] = None
            self.state["local_share_fps"] = None
            self.emit_state()
        elif cmd == "watch_remote_stream":
            self._watch_attempts += 1
            if self.drop_first_watch and self._watch_attempts == 1:
                return
            if self.state["remote_video_published_count"] > 0:
                self.state["remote_video_subscribed_count"] = 1
                self.state["remote_video_attached_count"] = 1
                self.state["remote_audio_subscribed_count"] = 1
                self.emit_state()
        elif cmd == "stop_watching_remote_stream":
            self.state["remote_video_subscribed_count"] = 0
            self.state["remote_video_attached_count"] = 0
            self.state["remote_audio_subscribed_count"] = 0
            self.emit_state()
        elif cmd == "hide_to_tray":
            self.state["in_tray"] = True
            self.emit_state()
        elif cmd == "show_from_tray":
            self.state["in_tray"] = False
            self.emit_state()
        elif cmd == "quit":
            self.state["shutting_down"] = True
            self.emit_state()
            self.proc.returncode = 0


class TestPerfBaselineCli(unittest.TestCase):
    def _parse_expect_error(self, argv: Sequence[str]) -> str:
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            with self.assertRaises(SystemExit) as ctx:
                pb.parse_args(argv)
        self.assertNotEqual(ctx.exception.code, 0)
        return err.getvalue()

    def test_auto_without_server_enables_local_stack(self) -> None:
        args = pb.parse_args(["--launch", "/tmp/ratrix", "--auto"])
        self.assertTrue(args.auto)
        self.assertTrue(args.local_stack)
        self.assertIsNone(args.server)
        self.assertEqual(args.phase_timeout, pb.DEFAULT_PHASE_TIMEOUT_SECONDS)

    def test_auto_with_explicit_server_and_peer(self) -> None:
        args = pb.parse_args([
            "--launch", "/tmp/ratrix",
            "--auto",
            "--server", "https://matrix.example.org",
            "--username", "alice",
            "--password", "secret1",
            "--room-id", "!room:example.org",
            "--peer-username", "bob",
            "--peer-password", "secret2",
            "--phase-timeout", "45.5",
        ])
        self.assertTrue(args.auto)
        self.assertFalse(args.local_stack)
        self.assertEqual(args.server, "https://matrix.example.org")
        self.assertEqual(args.username, "alice")
        self.assertEqual(args.password, "secret1")
        self.assertEqual(args.room_id, "!room:example.org")
        self.assertEqual(args.peer_username, "bob")
        self.assertEqual(args.peer_password, "secret2")
        self.assertEqual(args.phase_timeout, 45.5)

    def test_auto_cli_validation_errors(self) -> None:
        self._parse_expect_error(["--auto", "--attach", "1234"])
        self._parse_expect_error(["--launch", "/tmp/ratrix", "--auto", "--manual"])
        self._parse_expect_error(["--launch", "/tmp/ratrix", "--auto", "--server", "https://hs"])
        self._parse_expect_error([
            "--launch", "/tmp/ratrix", "--auto", "--server", "https://hs",
            "--username", "u", "--password", "p", "--local-stack",
        ])
        self._parse_expect_error([
            "--launch", "/tmp/ratrix", "--auto", "--server", "https://hs",
            "--username", "u", "--password", "p", "--peer-username", "bob",
        ])
        self._parse_expect_error(["--launch", "/tmp/ratrix", "--server", "https://hs"])


class TestBackwardCompatibleCompare(unittest.TestCase):
    def test_compare_missing_tray_phases_in_older_baseline(self) -> None:
        base_11 = pb._make_synthetic_report("v0.4.12", idle_rss=195.0)
        base_11["phases"].pop("closed_to_tray", None)
        base_11["phases"].pop("reopened_from_tray", None)
        base_11["recovery_deltas"] = pb.compute_recovery_deltas(base_11["phases"])

        cur_13 = pb._make_synthetic_report("v0.4.14", idle_rss=195.0)
        cur_13["phases"]["closed_to_tray"] = pb._make_synthetic_phase(
            rss_avg=80.0, pd_end=20.0, vram_avg=0.0, threads=14, fds=50, nv_fds=0, cpu_avg=0.1
        )
        cur_13["phases"]["reopened_from_tray"] = pb._make_synthetic_phase(
            rss_avg=196.0, pd_end=61.0, vram_avg=48.0, threads=22, fds=80, nv_fds=4, cpu_avg=0.7
        )
        cur_13["recovery_deltas"] = pb.compute_recovery_deltas(cur_13["phases"])

        diff = pb.compare_reports(base_11, cur_13)
        self.assertEqual(diff["overall"], "PASS")
        self.assertEqual(diff["regression_count"], 0)
        for tray_phase in ("closed_to_tray", "reopened_from_tray"):
            rows = [r for r in diff["rows"] if r["section"] == tray_phase]
            self.assertEqual(len(rows), 1, f"expected single N/A row for {tray_phase}")
            self.assertEqual(rows[0]["status"], "N/A")
            self.assertEqual(rows[0].get("note"), "missing-in-base")
            self.assertIsNone(rows[0]["base"])
            self.assertIsNotNone(rows[0]["current"])

        with tempfile.TemporaryDirectory(prefix="ratrix-cmp-test-") as td:
            bp = Path(td) / "base.json"
            cp = Path(td) / "cur.json"
            bp.write_text(pb.serialize_report(base_11), encoding="utf-8")
            cp.write_text(pb.serialize_report(cur_13), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                rc = pb.run_diff(str(bp), str(cp), fail_on_regression=True)
            self.assertEqual(rc, 0)

    def test_shared_mapping_rss_downgrade_independent_of_fd_memfd_thread_regressions(self) -> None:
        base = pb._make_synthetic_report("v0.4.13", idle_rss=200.0)
        p_base = base["phases"]["voice_call_encrypted"]
        p_base["rss_mb"] = {"avg": 200.0, "p95": 201.0, "max": 202.0, "end": 200.0}
        p_base["pss_mb"] = {"avg": 130.0, "max": 131.0, "end": 130.0}
        p_base["private_dirty_mb"] = {"avg": 60.0, "max": 60.0, "end": 60.0}
        p_base["pss_file_mb"] = {"end": 25.0}
        p_base["shared_clean_mb"] = {"end": 40.0}
        p_base["file_pmd_mapped_mb"] = {"end": 8.0}
        p_base["fds_total"] = {"max": 90, "end": 90}
        p_base["pipewire_memfd_count"] = {"end": 6}
        p_base["threads"] = {"avg": 24.0, "max": 24, "end": 24}

        cur = pb._make_synthetic_report("v0.4.14-fd-reg", idle_rss=200.0)
        p_cur = cur["phases"]["voice_call_encrypted"]
        p_cur["rss_mb"] = {"avg": 240.0, "p95": 241.0, "max": 242.0, "end": 240.0}
        p_cur["pss_mb"] = {"avg": 135.0, "max": 136.0, "end": 135.0}
        p_cur["private_dirty_mb"] = {"avg": 61.0, "max": 61.0, "end": 61.0}
        p_cur["pss_file_mb"] = {"end": 28.0}
        p_cur["shared_clean_mb"] = {"end": 62.0}
        p_cur["file_pmd_mapped_mb"] = {"end": 18.0}
        # Unrelated FD / PipeWire memfd / thread regressions in the same phase.
        p_cur["fds_total"] = {"max": 110, "end": 110}
        p_cur["pipewire_memfd_count"] = {"end": 12}
        p_cur["threads"] = {"avg": 30.0, "max": 30, "end": 30}

        diff = pb.compare_reports(base, cur)
        # Overall still fails due to the real FD/memfd/thread regressions...
        self.assertEqual(diff["overall"], "REGRESSION")
        # ...but rss_mb.* MUST still downgrade independently to INFO (shared-mapping-noise)
        # because pss_mb.end and private_dirty_mb.end both passed.
        for stat in ("avg", "max", "end"):
            row = next(
                r for r in diff["rows"]
                if r["section"] == "voice_call_encrypted" and r["metric"] == f"rss_mb.{stat}"
            )
            self.assertEqual(row["status"], "INFO")
            self.assertEqual(row.get("note"), "shared-mapping-noise")
        for real_reg in ("fds_total.end", "pipewire_memfd_count.end", "threads.end"):
            row = next(
                r for r in diff["rows"]
                if r["section"] == "voice_call_encrypted" and r["metric"] == real_reg
            )
            self.assertEqual(row["status"], "REGRESSION")

    def test_allocator_split_downgrades_heap_or_anon_only_when_hpa_and_private_dirty_pass(self) -> None:
        base = pb._make_synthetic_report("v0.4.13", idle_rss=200.0)
        p_base = base["phases"]["logged_in_idle"]
        p_base["private_dirty_mb"] = {"avg": 60.0, "max": 60.0, "end": 60.0}
        p_base["heap_mb"] = {"end": 20.0}
        p_base["anon_mb"] = {"end": 40.0}

        # Case 1: heap_mb shifts +18 MB while anon_mb drops -18 MB -> heap_plus_anon_mb delta == 0 (PASS)
        # and private_dirty_mb.end delta == 0 (PASS) -> heap_mb.end downgrades to INFO (allocator-split).
        cur_split = pb._make_synthetic_report("v0.4.14-split", idle_rss=200.0)
        p_split = cur_split["phases"]["logged_in_idle"]
        p_split["private_dirty_mb"] = {"avg": 60.0, "max": 60.0, "end": 60.0}
        p_split["heap_mb"] = {"end": 38.0}
        p_split["anon_mb"] = {"end": 22.0}
        diff_split = pb.compare_reports(base, cur_split)
        self.assertEqual(diff_split["overall"], "PASS")
        self.assertEqual(diff_split["regression_count"], 0)
        heap_row = next(
            r for r in diff_split["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "heap_mb.end"
        )
        self.assertEqual(heap_row["status"], "INFO")
        self.assertEqual(heap_row.get("note"), "allocator-split")

        # Case 2: anon_mb shifts +10 MB (WARN) while heap_mb drops -9 MB -> still PASS overall.
        cur_warn_split = pb._make_synthetic_report("v0.4.14-warn-split", idle_rss=200.0)
        p_ws = cur_warn_split["phases"]["logged_in_idle"]
        p_ws["private_dirty_mb"] = {"avg": 61.0, "max": 61.0, "end": 61.0}
        p_ws["heap_mb"] = {"end": 11.0}
        p_ws["anon_mb"] = {"end": 50.0}
        diff_ws = pb.compare_reports(base, cur_warn_split)
        self.assertEqual(diff_ws["overall"], "PASS")
        anon_row = next(
            r for r in diff_ws["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "anon_mb.end"
        )
        self.assertEqual(anon_row["status"], "INFO")
        self.assertEqual(anon_row.get("note"), "allocator-split")

        # Case 3: private_dirty_mb.end regresses -> heap_mb.end must NOT downgrade.
        cur_pd_reg = pb._make_synthetic_report("v0.4.14-pd-reg", idle_rss=200.0)
        p_pd = cur_pd_reg["phases"]["logged_in_idle"]
        p_pd["private_dirty_mb"] = {"avg": 82.0, "max": 82.0, "end": 82.0}
        p_pd["heap_mb"] = {"end": 38.0}
        p_pd["anon_mb"] = {"end": 22.0}
        diff_pd = pb.compare_reports(base, cur_pd_reg)
        self.assertEqual(diff_pd["overall"], "REGRESSION")
        heap_row_pd = next(
            r for r in diff_pd["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "heap_mb.end"
        )
        self.assertEqual(heap_row_pd["status"], "REGRESSION")
        self.assertIsNone(heap_row_pd.get("note"))

    def test_shared_mapping_rss_downgrades_to_info_and_passes(self) -> None:
        base = pb._make_synthetic_report("v0.4.13", idle_rss=200.0)
        p_base = base["phases"]["logged_in_idle"]
        p_base["pss_mb"] = {"avg": 130.0, "max": 131.0, "end": 130.0}
        p_base["private_dirty_mb"] = {"avg": 60.0, "max": 60.0, "end": 60.0}
        p_base["pss_file_mb"] = {"end": 25.0}
        p_base["shared_clean_mb"] = {"end": 40.0}
        p_base["file_pmd_mapped_mb"] = {"end": 8.0}

        cur = pb._make_synthetic_report("v0.4.14", idle_rss=240.0)
        p_cur = cur["phases"]["logged_in_idle"]
        p_cur["pss_mb"] = {"avg": 135.0, "max": 136.0, "end": 135.0}
        p_cur["private_dirty_mb"] = {"avg": 61.0, "max": 61.0, "end": 61.0}
        p_cur["pss_file_mb"] = {"end": 28.0}
        p_cur["shared_clean_mb"] = {"end": 62.0}
        p_cur["file_pmd_mapped_mb"] = {"end": 18.0}

        diff = pb.compare_reports(base, cur)
        self.assertEqual(diff["overall"], "PASS")
        self.assertEqual(diff["regression_count"], 0)
        for stat in ("avg", "max", "end"):
            row = next(
                r for r in diff["rows"]
                if r["section"] == "logged_in_idle" and r["metric"] == f"rss_mb.{stat}"
            )
            self.assertEqual(row["status"], "INFO")
            self.assertEqual(row.get("note"), "shared-mapping-noise")

        with tempfile.TemporaryDirectory(prefix="ratrix-shm-test-") as td:
            bp = Path(td) / "base.json"
            cp = Path(td) / "cur.json"
            bp.write_text(pb.serialize_report(base), encoding="utf-8")
            cp.write_text(pb.serialize_report(cur), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                rc = pb.run_diff(str(bp), str(cp), fail_on_regression=True)
            self.assertEqual(rc, 0)

    def test_real_pss_private_dirty_and_heap_plus_anon_fail_gate(self) -> None:
        base = pb._make_synthetic_report("v0.4.13", idle_rss=200.0)
        p_base = base["phases"]["logged_in_idle"]
        p_base["pss_mb"] = {"avg": 130.0, "max": 131.0, "end": 130.0}
        p_base["private_dirty_mb"] = {"avg": 60.0, "max": 60.0, "end": 60.0}
        p_base["heap_mb"] = {"avg": 30.0, "max": 30.0, "end": 30.0}
        p_base["anon_mb"] = {"avg": 35.0, "max": 35.0, "end": 35.0}
        p_base["shared_clean_mb"] = {"end": 40.0}
        p_base["file_pmd_mapped_mb"] = {"end": 8.0}

        # 1. Real PSS regression (> +15% AND > +25 MB).
        cur_pss = pb._make_synthetic_report("v0.4.14-pss", idle_rss=240.0)
        cur_pss["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 160.0, "max": 161.0, "end": 160.0}
        cur_pss["phases"]["logged_in_idle"]["shared_clean_mb"] = {"end": 75.0}
        diff_pss = pb.compare_reports(base, cur_pss)
        pss_row = next(
            r for r in diff_pss["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "pss_mb.end"
        )
        self.assertEqual(pss_row["status"], "REGRESSION")
        self.assertEqual(diff_pss["overall"], "REGRESSION")

        # 2. Real private_dirty_mb regression.
        cur_pd = pb._make_synthetic_report("v0.4.14-pd", idle_rss=240.0)
        cur_pd["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 135.0, "max": 136.0, "end": 135.0}
        cur_pd["phases"]["logged_in_idle"]["private_dirty_mb"] = {"avg": 82.0, "max": 82.0, "end": 82.0}
        cur_pd["phases"]["logged_in_idle"]["shared_clean_mb"] = {"end": 75.0}
        diff_pd = pb.compare_reports(base, cur_pd)
        pd_row = next(
            r for r in diff_pd["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "private_dirty_mb.end"
        )
        self.assertEqual(pd_row["status"], "REGRESSION")
        self.assertEqual(diff_pd["overall"], "REGRESSION")

        # 3. Real heap_plus_anon_mb regression (> +25% AND > +20 MB).
        cur_hpa = pb._make_synthetic_report("v0.4.14-hpa", idle_rss=240.0)
        cur_hpa["phases"]["logged_in_idle"]["pss_mb"] = {"avg": 135.0, "max": 136.0, "end": 135.0}
        cur_hpa["phases"]["logged_in_idle"]["heap_mb"] = {"avg": 42.0, "max": 42.0, "end": 42.0}
        cur_hpa["phases"]["logged_in_idle"]["anon_mb"] = {"avg": 45.0, "max": 45.0, "end": 45.0}
        cur_hpa["phases"]["logged_in_idle"]["shared_clean_mb"] = {"end": 75.0}
        diff_hpa = pb.compare_reports(base, cur_hpa)
        hpa_row = next(
            r for r in diff_hpa["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "heap_plus_anon_mb"
        )
        self.assertEqual(hpa_row["status"], "REGRESSION")
        self.assertEqual(diff_hpa["overall"], "REGRESSION")

        # Non-zero exit under --fail-on-regression.
        with tempfile.TemporaryDirectory(prefix="ratrix-reg-test-") as td:
            bp = Path(td) / "base.json"
            bp.write_text(pb.serialize_report(base), encoding="utf-8")
            for name, rep in (("pss", cur_pss), ("pd", cur_pd), ("hpa", cur_hpa)):
                cp = Path(td) / f"{name}.json"
                cp.write_text(pb.serialize_report(rep), encoding="utf-8")
                with contextlib.redirect_stdout(io.StringIO()):
                    rc = pb.run_diff(str(bp), str(cp), fail_on_regression=True)
                self.assertNotEqual(rc, 0, f"expected non-zero exit for {name}")

    def test_closed_to_tray_vram_teardown_guard(self) -> None:
        # Older baseline lacking closed_to_tray.
        base_11 = pb._make_synthetic_report("v0.4.12", idle_rss=195.0)
        base_11["phases"].pop("closed_to_tray", None)
        base_11["phases"].pop("reopened_from_tray", None)
        base_11["recovery_deltas"] = pb.compute_recovery_deltas(base_11["phases"])

        cur_leak = pb._make_synthetic_report("v0.4.14-vram-leak", idle_rss=195.0)
        cur_leak["phases"]["closed_to_tray"] = pb._make_synthetic_phase(
            rss_avg=80.0, pd_end=20.0, vram_avg=12.0, threads=14, fds=50, nv_fds=1, cpu_avg=0.1
        )
        cur_leak["recovery_deltas"] = pb.compute_recovery_deltas(cur_leak["phases"])

        diff_leak = pb.compare_reports(base_11, cur_leak)
        self.assertEqual(diff_leak["overall"], "REGRESSION")
        vram_row = next(
            r for r in diff_leak["rows"]
            if r["section"] == "closed_to_tray" and r["metric"] == "vram_mb.max"
        )
        self.assertEqual(vram_row["status"], "REGRESSION")
        self.assertEqual(vram_row.get("note"), "tray-vram-not-released")

        # Baseline WITH closed_to_tray=0.0 MB: leak still triggers REGRESSION; 0.0 MB passes.
        base_13 = pb._make_synthetic_report("v0.4.13", idle_rss=195.0)
        base_13["phases"]["closed_to_tray"] = pb._make_synthetic_phase(
            rss_avg=80.0, pd_end=20.0, vram_avg=0.0, threads=14, fds=50, nv_fds=0, cpu_avg=0.1
        )
        base_13["recovery_deltas"] = pb.compute_recovery_deltas(base_13["phases"])

        cur_clean = pb._make_synthetic_report("v0.4.14-clean", idle_rss=195.0)
        cur_clean["phases"]["closed_to_tray"] = pb._make_synthetic_phase(
            rss_avg=80.0, pd_end=20.0, vram_avg=0.0, threads=14, fds=50, nv_fds=0, cpu_avg=0.1
        )
        cur_clean["recovery_deltas"] = pb.compute_recovery_deltas(cur_clean["phases"])

        diff_clean = pb.compare_reports(base_13, cur_clean)
        self.assertEqual(diff_clean["overall"], "PASS")
        clean_row = next(
            r for r in diff_clean["rows"]
            if r["section"] == "closed_to_tray" and r["metric"] == "vram_mb.max"
        )
        self.assertEqual(clean_row["status"], "PASS")

    def test_priv_clean_shift_downgrades_and_allows_rss_downgrade(self) -> None:
        base = pb._make_synthetic_report("v0.4.13", idle_rss=200.0)
        p_base = base["phases"]["logged_in_idle"]
        p_base["private_dirty_mb"] = {"avg": 60.0, "max": 61.0, "end": 60.0}
        p_base["private_clean_mb"] = {"end": 55.0}
        p_base["pss_mb"] = {"avg": 130.0, "max": 131.0, "end": 130.0}
        p_base["pss_file_mb"] = {"end": 25.0}
        p_base["shared_clean_mb"] = {"end": 40.0}
        p_base["file_pmd_mapped_mb"] = {"end": 8.0}
        p_base["heap_mb"] = {"end": 25.0}
        p_base["anon_mb"] = {"end": 35.0}

        # PrivDirty jumps +34 MB while PrivClean drops -32 MB (total private delta +2 MB <= +15 MB),
        # PSS and heap_plus_anon both PASS, and shared_clean + file_pmd explain RSS jump.
        cur = pb._make_synthetic_report("v0.4.14-shift", idle_rss=240.0)
        p_cur = cur["phases"]["logged_in_idle"]
        p_cur["private_dirty_mb"] = {"avg": 94.0, "max": 95.0, "end": 94.0}
        p_cur["private_clean_mb"] = {"end": 23.0}
        p_cur["pss_mb"] = {"avg": 133.0, "max": 134.0, "end": 133.0}
        p_cur["pss_file_mb"] = {"end": 28.0}
        p_cur["shared_clean_mb"] = {"end": 62.0}
        p_cur["file_pmd_mapped_mb"] = {"end": 18.0}
        p_cur["heap_mb"] = {"end": 26.0}
        p_cur["anon_mb"] = {"end": 36.0}

        diff = pb.compare_reports(base, cur)
        self.assertEqual(diff["overall"], "PASS")
        self.assertEqual(diff["regression_count"], 0)
        pd_row = next(
            r for r in diff["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "private_dirty_mb.end"
        )
        self.assertEqual(pd_row["status"], "INFO")
        self.assertEqual(pd_row.get("note"), "priv-clean-shift")
        rss_row = next(
            r for r in diff["rows"]
            if r["section"] == "logged_in_idle" and r["metric"] == "rss_mb.end"
        )
        self.assertEqual(rss_row["status"], "INFO")
        self.assertEqual(rss_row.get("note"), "shared-mapping-noise")

        with tempfile.TemporaryDirectory(prefix="ratrix-pcs-pass-") as td:
            bp = Path(td) / "base.json"
            cp = Path(td) / "cur.json"
            bp.write_text(pb.serialize_report(base), encoding="utf-8")
            cp.write_text(pb.serialize_report(cur), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                rc = pb.run_diff(str(bp), str(cp), fail_on_regression=True)
            self.assertEqual(rc, 0)

    def test_real_private_dirty_leak_stays_regression(self) -> None:
        base = pb._make_synthetic_report("v0.4.13", idle_rss=200.0)
        p_base = base["phases"]["logged_in_idle"]
        p_base["private_dirty_mb"] = {"avg": 60.0, "max": 61.0, "end": 60.0}
        p_base["private_clean_mb"] = {"end": 55.0}
        p_base["pss_mb"] = {"avg": 130.0, "max": 131.0, "end": 130.0}
        p_base["heap_mb"] = {"end": 25.0}
        p_base["anon_mb"] = {"end": 35.0}

        # Case 1: total private memory grows > +15 MB (PrivClean stays flat).
        cur_total = pb._make_synthetic_report("v0.4.14-total-leak", idle_rss=200.0)
        pt = cur_total["phases"]["logged_in_idle"]
        pt["private_dirty_mb"] = {"avg": 90.0, "max": 91.0, "end": 90.0}
        pt["private_clean_mb"] = {"end": 50.0}
        pt["pss_mb"] = {"avg": 133.0, "max": 134.0, "end": 133.0}
        pt["heap_mb"] = {"end": 25.0}
        pt["anon_mb"] = {"end": 35.0}

        # Case 2: heap_plus_anon_mb regresses even though total private is flat.
        cur_hpa = pb._make_synthetic_report("v0.4.14-hpa-leak", idle_rss=200.0)
        ph = cur_hpa["phases"]["logged_in_idle"]
        ph["private_dirty_mb"] = {"avg": 90.0, "max": 91.0, "end": 90.0}
        ph["private_clean_mb"] = {"end": 25.0}
        ph["pss_mb"] = {"avg": 133.0, "max": 134.0, "end": 133.0}
        ph["heap_mb"] = {"end": 42.0}
        ph["anon_mb"] = {"end": 46.0}

        # Case 3: pss_mb regresses even though total private is flat.
        cur_pss = pb._make_synthetic_report("v0.4.14-pss-leak", idle_rss=200.0)
        pp = cur_pss["phases"]["logged_in_idle"]
        pp["private_dirty_mb"] = {"avg": 90.0, "max": 91.0, "end": 90.0}
        pp["private_clean_mb"] = {"end": 25.0}
        pp["pss_mb"] = {"avg": 162.0, "max": 163.0, "end": 162.0}
        pp["heap_mb"] = {"end": 25.0}
        pp["anon_mb"] = {"end": 35.0}

        with tempfile.TemporaryDirectory(prefix="ratrix-pcs-fail-") as td:
            bp = Path(td) / "base.json"
            bp.write_text(pb.serialize_report(base), encoding="utf-8")
            for name, rep in (("total", cur_total), ("hpa", cur_hpa), ("pss", cur_pss)):
                diff = pb.compare_reports(base, rep)
                pd_row = next(
                    r for r in diff["rows"]
                    if r["section"] == "logged_in_idle" and r["metric"] == "private_dirty_mb.end"
                )
                self.assertEqual(pd_row["status"], "REGRESSION", f"{name} must stay REGRESSION")
                self.assertIsNone(pd_row.get("note"))
                self.assertEqual(diff["overall"], "REGRESSION")
                cp = Path(td) / f"{name}.json"
                cp.write_text(pb.serialize_report(rep), encoding="utf-8")
                with contextlib.redirect_stdout(io.StringIO()):
                    rc = pb.run_diff(str(bp), str(cp), fail_on_regression=True)
                self.assertNotEqual(rc, 0, f"{name} must fail --fail-on-regression")

    def test_dirty_sub_buckets_backward_compatible_with_older_baseline(self) -> None:
        base_old = pb._make_synthetic_report("v0.4.12-no-dirty-buckets", idle_rss=195.0)
        for p in base_old["phases"].values():
            if isinstance(p, dict):
                for key in pb.DIRTY_BUCKET_KEYS:
                    p.pop(key, None)

        cur_new = pb._make_synthetic_report("v0.4.14-with-dirty-buckets", idle_rss=195.0)
        cur_p = cur_new["phases"]["logged_in_idle"]
        cur_p["gpu_drm_dirty_mb"] = {"end": 12.5}
        cur_p["memfd_shm_dirty_mb"] = {"end": 3.25}
        cur_p["shared_lib_dirty_mb"] = {"end": 8.0}
        cur_p["stack_dirty_mb"] = {"end": 1.5}
        cur_p["binary_other_dirty_mb"] = {"end": 4.75}

        diff = pb.compare_reports(base_old, cur_new)
        self.assertEqual(diff["overall"], "PASS")
        self.assertEqual(diff["regression_count"], 0)
        for key in pb.DIRTY_BUCKET_KEYS:
            row = next(
                r for r in diff["rows"]
                if r["section"] == "logged_in_idle" and r["metric"] == f"{key}.end"
            )
            self.assertEqual(row["status"], "N/A")
            self.assertIsNone(row["base"])
            self.assertIsNotNone(row["current"])

        md = pb.format_report_markdown(cur_new, comparison=diff)
        self.assertIn("`Private_Dirty` Sub-Buckets", md)
        self.assertIn("12.50", md)


class TestAutoControllerEndToEnd(unittest.TestCase):
    def _run_simulated_auto(
        self,
        tmp: Path,
        argv_extra: Sequence[str] = (),
        *,
        drop_first_watch: bool = False,
        freeze_on_cmd: Optional[str] = None,
        use_external_server: bool = False,
    ) -> Dict[str, Any]:
        fake_bin = tmp / "ratrix"
        fake_bin.write_bytes(b"#!/bin/sh\n")
        out_dir = tmp / "out"
        stack = _FakeStack(tmp)
        clock = [0.0]
        created_dirs: List[Path] = []
        sims: Dict[str, _SimulatedRatrix] = {}
        launched: List[Tuple[str, _FakeProc, Dict[str, str]]] = []
        sampled_phases: List[str] = []

        def _xdg_factory(prefix: str) -> Tuple[Path, Dict[str, str]]:
            d = Path(tempfile.mkdtemp(prefix=prefix, dir=str(tmp))).resolve()
            created_dirs.append(d)
            env = local_test_stack.build_isolated_xdg_env(d)
            Path(env["RATRIX_STORE_DIR"]).mkdir(parents=True, exist_ok=True)
            return d, env

        def _launch_fn(
            binary: str,
            store_dir: Optional[str],
            extra_args: Sequence[str],
            *,
            env_override: Optional[Dict[str, str]] = None,
        ) -> Tuple[_FakeProc, Path]:
            env = dict(env_override or {})
            role = "primary" if not launched else "peer"
            proc = _FakeProc(2000 + len(launched), role)
            launched.append((role, proc, env))
            sim = _SimulatedRatrix(
                proc,
                Path(env[pb.PERF_STATE_FILE_ENV]),
                Path(env[pb.PERF_CONTROL_FILE_ENV]),
                drop_first_watch=(drop_first_watch and role == "primary"),
                freeze_on_cmd=(freeze_on_cmd if role == "primary" else None),
            )
            sims[role] = sim
            return proc, Path(binary)

        def _sleep_fn(dt_s: float) -> None:
            clock[0] += dt_s
            peer_sim = sims.get("peer")
            if peer_sim is not None:
                peer_sim.step()
            primary_sim = sims.get("primary")
            if primary_sim is not None:
                primary_sim.step(peer=peer_sim)

        def _is_alive_fn(_pid: int, proc: Optional[Any]) -> Tuple[bool, Optional[int]]:
            if proc is None:
                return True, None
            code = proc.poll()
            return (code is None, code)

        def _sample_fn(spec: pb.PhaseSpec, pid: int, **kwargs: Any) -> Dict[str, Any]:
            sampled_phases.append(spec.name)
            if spec.name == "closed_to_tray":
                return pb._make_synthetic_phase(rss_avg=85.0, pd_end=20.0, vram_avg=None, nv_fds=0)
            return pb._make_synthetic_phase(rss_avg=190.0, pd_end=60.0, vram_avg=48.0, nv_fds=4)

        def _prov_fn(**kw: Any) -> Dict[str, Any]:
            return {
                "version": kw["version"],
                "git_commit": "deadbeef1234",
                "git_dirty": False,
                "timestamp_utc": "2026-12-27T00:00:00+00:00",
                "mode": "launch",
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

        argv = [
            "--launch", str(fake_bin),
            "--auto",
            "--version", "v0.4.14-auto",
            "--output-dir", str(out_dir),
            "--phase-timeout", "10.0",
        ]
        if use_external_server:
            argv += ["--server", "https://matrix.example.org", "--username", "alice", "--password", "pw-alice"]
        argv += list(argv_extra)

        args = pb.parse_args(argv)
        exc: Optional[BaseException] = None
        rc: Optional[int] = None
        with contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
            try:
                rc = pb.run_capture(
                    args,
                    _stack_factory=lambda: stack,
                    _launch_fn=_launch_fn,
                    _xdg_factory=_xdg_factory,
                    _sample_phase_fn=_sample_fn,
                    _provenance_fn=_prov_fn,
                    _clock_fn=lambda: clock[0],
                    _sleep_fn=_sleep_fn,
                    _is_alive_fn=_is_alive_fn,
                    _room_resolver_fn=lambda *_a: "!ext:example.org",
                )
            except BaseException as err:  # noqa: BLE001
                exc = err

        rep_path = out_dir / "v0.4.14-auto.json"
        rep = pb.load_report(rep_path) if rep_path.exists() else None
        return {
            "rc": rc,
            "exc": exc,
            "stack": stack,
            "sims": sims,
            "launched": launched,
            "created_dirs": created_dirs,
            "sampled_phases": sampled_phases,
            "report": rep,
        }

    def test_full_13_phase_auto_emits_exact_commands_and_tears_down(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ratrix-auto-e2e-") as td:
            res = self._run_simulated_auto(Path(td), drop_first_watch=True)
            self.assertIsNone(res["exc"])
            self.assertEqual(res["rc"], 0)
            self.assertEqual(len(res["sampled_phases"]), 12)
            self.assertEqual(
                res["sampled_phases"],
                [p.name for p in pb.PHASES if not p.is_shutdown],
            )

            primary_cmds = res["sims"]["primary"].seen_commands
            peer_cmds = res["sims"]["peer"].seen_commands

            # Verify exact primary command sequence (with watch_remote_stream retry).
            self.assertEqual(
                primary_cmds,
                [
                    {"cmd": "login", "homeserver_url": "http://127.0.0.1:8008", "username": "alice", "password": "pw-alice"},
                    {"cmd": "join_call", "room_id": "!enc:localhost"},
                    {"cmd": "leave_call"},
                    {"cmd": "join_call", "room_id": "!enc:localhost"},
                    {"cmd": "start_screenshare", "width": 1920, "height": 1080, "fps": 60, "synthetic": True},
                    {"cmd": "stop_screenshare"},
                    {"cmd": "watch_remote_stream"},
                    {"cmd": "watch_remote_stream"},
                    {"cmd": "stop_watching_remote_stream"},
                    {"cmd": "leave_call"},
                    {"cmd": "hide_to_tray"},
                    {"cmd": "show_from_tray"},
                    {"cmd": "quit"},
                ],
            )

            # Verify exact peer command sequence.
            self.assertEqual(
                peer_cmds,
                [
                    {"cmd": "login", "homeserver_url": "http://127.0.0.1:8008", "username": "bob", "password": "pw-bob"},
                    {"cmd": "join_call", "room_id": "!enc:localhost"},
                    {"cmd": "start_screenshare", "width": 1920, "height": 1080, "fps": 60, "synthetic": True},
                    {"cmd": "stop_screenshare"},
                    {"cmd": "leave_call"},
                    {"cmd": "quit"},
                ],
            )

            # Verify tray VRAM teardown recorded 0.0 and recovery delta is -48.0.
            rep = res["report"]
            self.assertIsNotNone(rep)
            self.assertEqual(rep["phases"]["closed_to_tray"]["vram_mb"], {"avg": 0.0, "max": 0.0, "end": 0.0})
            self.assertEqual(
                rep["recovery_deltas"]["closed_to_tray_vs_post_disconnect_delta"]["vram_mb"],
                -48.0,
            )
            self.assertEqual(rep["shutdown_check"]["status"], "PASS")
            self.assertTrue(res["stack"].started and res["stack"].torn_down)
            self.assertTrue(all(not d.exists() for d in res["created_dirs"]))

    def test_auto_skip_phases_resilience(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ratrix-auto-skip-") as td:
            res = self._run_simulated_auto(
                Path(td),
                argv_extra=[
                    "--skip-phases",
                    "logged_out_idle,voice_call_encrypted,remote_share_stopped_watching,closed_to_tray",
                ],
            )
            self.assertIsNone(res["exc"])
            self.assertEqual(res["rc"], 0)
            self.assertNotIn("logged_out_idle", res["sampled_phases"])
            self.assertNotIn("voice_call_encrypted", res["sampled_phases"])
            self.assertNotIn("remote_share_stopped_watching", res["sampled_phases"])
            self.assertNotIn("closed_to_tray", res["sampled_phases"])
            self.assertIn("reopened_from_tray", res["sampled_phases"])
            self.assertIn("post_remote_share", res["sampled_phases"])
            self.assertTrue(res["stack"].torn_down)
            self.assertTrue(all(not d.exists() for d in res["created_dirs"]))

    def test_auto_external_server_without_peer_skips_remote_phases_cleanly(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ratrix-auto-ext-") as td:
            res = self._run_simulated_auto(Path(td), use_external_server=True)
            self.assertIsNone(res["exc"])
            self.assertEqual(res["rc"], 0)
            self.assertFalse(res["stack"].started)
            self.assertNotIn("peer", res["sims"])
            rep = res["report"]
            for p_name in ("remote_share_1080p60", "remote_share_stopped_watching", "post_remote_share"):
                self.assertEqual(rep["phases"][p_name]["status"], "skipped")
                self.assertEqual(rep["phases"][p_name].get("skip_reason"), "no_peer_credentials")
            self.assertIn("closed_to_tray", res["sampled_phases"])
            self.assertIn("reopened_from_tray", res["sampled_phases"])
            self.assertTrue(all(not d.exists() for d in res["created_dirs"]))

    def test_auto_timeout_tears_down_primary_peer_stack_and_temp_dirs(self) -> None:
        with tempfile.TemporaryDirectory(prefix="ratrix-auto-timeout-") as td:
            res = self._run_simulated_auto(Path(td), freeze_on_cmd="watch_remote_stream")
            self.assertIsInstance(res["exc"], pb.BaselineError)
            self.assertIn("timed out", str(res["exc"]))
            self.assertTrue(res["stack"].torn_down)
            for _role, proc, _env in res["launched"]:
                self.assertIsNotNone(proc.poll(), f"{proc.role} was not stopped on timeout")
            self.assertTrue(all(not d.exists() for d in res["created_dirs"]))


if __name__ == "__main__":
    unittest.main()
