"""Run with uv run scripts/test-bench-resident.py."""

import contextlib
import ctypes
import io
import json
import os
import re
import runpy
import socket
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock, call, patch

bench = runpy.run_path(str(Path(__file__).with_name("bench-resident.py")))


class ResidentTests(unittest.TestCase):
    def test_rusage_v4_matches_resident_audit_and_the_macos_layout(self):
        audit = bench["ROOT"] / ".agents/skills/verify-meowoo/scripts/verify-meowoo.sh"
        layout = audit.read_text().split("class RUsageInfoV4(ctypes.Structure):", 1)[1]
        names = re.findall(
            r'\("(ri_\w+)", ctypes\.', layout.split("lib = ctypes.CDLL", 1)[0]
        )
        usage = bench["Usage"]
        self.assertEqual(names, [name for name, _ in usage._fields_])
        self.assertEqual(ctypes.sizeof(usage), 296)
        self.assertEqual(usage.ri_phys_footprint.offset, 72)
        self.assertEqual(usage.ri_lifetime_max_phys_footprint.offset, 240)
        with patch.object(ctypes, "CDLL") as library:
            read = library.return_value.proc_pid_rusage
            read.return_value = 1
            daemon = Mock(pid=23)
            daemon.poll.return_value = None
            sample = bench["sampler"]()
            with self.assertRaises(OSError):
                sample(daemon)
            read.return_value = 0
            with self.assertRaisesRegex(RuntimeError, "invalid process memory"):
                sample(daemon)
            daemon.poll.return_value = 0
            with self.assertRaisesRegex(RuntimeError, "exited"):
                sample(daemon)
            self.assertEqual(read.call_count, 2)

    def test_environment_cannot_inherit_a_production_instance_or_worker_override(self):
        host = {
            "MEOWOO_HELPER_SOCKET": "live",
            "MEOWOO_NO_SYSPROXY": "0",
            "MEOWOO_APP_UPDATE_PRIVATE_KEY": "unused",
            "MEOW_KEY": "unused",
            "TOKIO_WORKER_THREADS": "7",
            "DYLD_INSERT_LIBRARIES": "unused",
        }
        with (
            patch.dict(os.environ, host, clear=True),
            patch.object(socket, "socket") as port,
        ):
            port.return_value.__enter__.return_value.getsockname.return_value = (
                "127.0.0.1",
                12345,
            )
            env = bench["environment"]("isolated", Path("verified"))
        for name, value in host.items():
            self.assertNotEqual(env.get(name), value)
        for key in ("HOME", "TMPDIR", "MEOWOO_DATA_DIR"):
            self.assertEqual(env[key], "isolated")
        for key in ("MEOWOO_DEV", "MEOWOO_NO_TRAY", "MEOWOO_NO_SYSPROXY"):
            self.assertEqual(env[key], "1")
        self.assertEqual(env["MEOWOO_CORE_BINARY"], "verified")
        self.assertEqual(env["MEOWOO_MIXED_PORT"], "12345")

    def test_long_tmpdir_falls_back_to_short_private_home_and_cleans_up(self):
        with tempfile.TemporaryDirectory() as parent:
            long = Path(parent) / ("x" * 110)
            long.mkdir()
            with (
                patch.object(tempfile, "tempdir", str(long)),
                bench["private_home"]() as scratch,
            ):
                path = Path(scratch)
                self.assertLess(len(bytes(path / "controller.sock")), 104)
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700)
            self.assertFalse(path.exists())
            self.assertFalse(list(long.iterdir()))

    def test_no_core_or_wrong_frame_cannot_produce_a_zero_work_sample(self):
        with tempfile.TemporaryDirectory() as scratch:
            root = Path(scratch)
            with self.assertRaisesRegex(RuntimeError, "core"):
                bench["check_core"](root)
            tree = root / "tree.json"
            tree.write_text('["page-Dns","内核运行中"]')
            with patch.object(subprocess, "run"), self.assertRaises(FileNotFoundError):
                bench["window"]("window", "socket", "Dns", {}, root, None)

            def wrong_page(*args, **kwargs):
                tree.write_text(
                    json.dumps(
                        {
                            "accessibility": {
                                "key": "page-Rules",
                                "name": "内核运行中",
                            },
                            "warnings": ["page-Dns"],
                        },
                        ensure_ascii=False,
                    )
                )

            with (
                patch.object(subprocess, "run", side_effect=wrong_page),
                self.assertRaisesRegex(RuntimeError, "missing live page Dns"),
            ):
                bench["window"]("window", "socket", "Dns", {}, root, None)

            def frame(*args, **kwargs):
                tree.write_text(
                    json.dumps(
                        {
                            "accessibility": {
                                "children": [
                                    {"key": "page-Dns"},
                                    {"name": "内核运行中"},
                                ]
                            }
                        }
                    )
                )

            with patch.object(subprocess, "run", side_effect=frame):
                bench["window"]("window", "socket", "Dns", {}, root, None)

    def test_core_checks_liveness_without_signalling_an_invalid_pid(self):
        with (
            tempfile.TemporaryDirectory() as scratch,
            patch.object(Path, "is_socket", return_value=True),
            patch.object(os, "kill") as probe,
        ):
            pid = Path(scratch, "meow.pid")
            for value in ("0", "-1", "1", "999999999999", "42x", ""):
                pid.write_text(value)
                with self.assertRaisesRegex(RuntimeError, "core"):
                    bench["check_core"](scratch)
            probe.assert_not_called()
            pid.write_text("42\n")
            bench["check_core"](scratch)
            probe.assert_called_once_with(42, 0)
            probe.side_effect = ProcessLookupError
            with self.assertRaises(ProcessLookupError):
                bench["check_core"](scratch)

    def test_stop_fails_on_early_exit_nonzero_status_or_timeout_and_always_reaps(self):
        daemon = Mock(returncode=0)
        daemon.poll.return_value = 0
        with self.assertRaisesRegex(RuntimeError, "stopped early"):
            bench["stop"](daemon)
        daemon.terminate.assert_not_called()
        daemon.poll.return_value = None
        daemon.wait.return_value = 7
        with self.assertRaisesRegex(RuntimeError, "returned 7"):
            bench["stop"](daemon)
        daemon.wait.side_effect = [subprocess.TimeoutExpired("daemon", 6), -9]
        with self.assertRaises(subprocess.TimeoutExpired):
            bench["stop"](daemon)
        daemon.kill.assert_called_once()
        self.assertEqual(daemon.wait.call_args_list[-2:], [call(timeout=6), call()])

    def test_independent_medians_include_cold_open_midpoint_last_and_settled(self):
        def run(n):
            return [[n + i, 10 * i, 8 * i, 2 * n] for i in range(26)]

        values = list(
            bench["compare"](([run(10), run(30), run(300)], [run(2), run(8)]), 24)
        )
        self.assertEqual({i for i, *_ in values}, {0, 1, 12, 24, 25})
        self.assertEqual(len(values), 20)
        self.assertIn((12, "physical", 42, 17), values)
        self.assertIn((1, "peak_physical", 60, 10), values)
        self.assertEqual(len(list(bench["compare"](([run(1)], [run(2)]), 0))), 8)

    def test_check_rejects_a_single_memory_increase_after_saving_evidence(self):
        main = bench["main"]
        with tempfile.TemporaryDirectory() as scratch:
            run = Path(scratch)
            (run / "target").mkdir()
            for name in ("before", "after"):
                root = run / name
                root.mkdir()
                for binary in ("meowoo", "meowoo-window"):
                    (root / binary).touch(mode=0o700)
            args = [
                "bench",
                str(run / "before"),
                str(run / "after"),
                "--rounds",
                "2",
                "--windows",
                "0",
                "--check",
            ]
            order = []

            def measure(release, core, out, count, sample):
                order.append(release.name)
                n = int(release.name == "after")
                return [[1, 2, n, 3], [1, 2, n, 3 + n]]

            with (
                patch.object(sys, "platform", "darwin"),
                patch.object(sys, "argv", args),
                patch.object(subprocess, "check_output", return_value="core"),
                patch.dict(main.__globals__, ROOT=run, measure=measure, sampler=Mock()),
                contextlib.redirect_stdout(io.StringIO()),
                self.assertRaisesRegex(
                    SystemExit, r"^memory regressions \[\(1, 'peak_physical'\)\]$"
                ),
            ):
                main()
            self.assertEqual(order, ["before", "after", "after", "before"])
            (evidence,) = (run / "target").iterdir()
            self.assertEqual(
                len(json.loads((evidence / "samples.json").read_text())["after"]), 2
            )
            self.assertIn(
                "1\tpeak_physical\t3.0\t4.0", (evidence / "summary.tsv").read_text()
            )


if __name__ == "__main__":
    unittest.main()
