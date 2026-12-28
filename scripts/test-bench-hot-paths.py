"""Run with uv run scripts/test-bench-hot-paths.py."""

import contextlib
import io
import json
import runpy
import subprocess
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory
from unittest.mock import Mock, patch

bench = runpy.run_path(str(Path(__file__).with_name("bench-hot-paths.py")))


class BenchmarkTests(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.run_dir = Path(directory.name)
        for name in ("before", "after"):
            (self.run_dir / name).mkdir()
        output = contextlib.redirect_stdout(io.StringIO())
        output.__enter__()
        self.addCleanup(output.__exit__, None, None, None)

    def test_output_verification_preserves_evidence_and_rejects_empty_dumps(self):
        verify = bench["verify"]
        with patch.object(
            subprocess, "check_output", side_effect=[b"ab", b"cd", b"", b""]
        ):
            with self.assertRaisesRegex(ValueError, "Different outputs"):
                verify(self.run_dir, "hot_paths", "--dump", "out")
            self.assertEqual((self.run_dir / "before/out").read_bytes(), b"ab")
            self.assertEqual((self.run_dir / "after/out").read_bytes(), b"cd")
            with self.assertRaisesRegex(ValueError, "Missing output"):
                verify(self.run_dir, "hot_paths", "--dump", "out")
        self.assertFalse((self.run_dir / "out").exists())

    def test_interleaves_versions_and_uses_independent_medians(self):
        def output(ns, rss, footprint):
            memory = f"{rss}  maximum resident set size\n{footprint}  peak memory footprint\n"
            return subprocess.CompletedProcess([], 0, f"strict {ns}\n", memory)

        samples = [
            output(100, 104, 204),
            output(49, 97, 154),
            output(50, 99, 149),
            output(99, 99, 195),
            output(800, 100, 200),
            output(500, 98, 150),
        ]
        with patch.object(subprocess, "run", side_effect=samples) as measure:
            misses = bench["compare"](self.run_dir, {"strict": "profile_paths"}, 3)
        self.assertEqual(misses, [])
        calls = [entry.args[0] for entry in measure.call_args_list]
        self.assertEqual(
            [a[2].parent.name for a in calls],
            ["before", "after", "after", "before", "before", "after"],
        )
        self.assertTrue(all(a[-1] == self.run_dir / "strict-input" for a in calls))
        raw = (self.run_dir / "samples.jsonl").read_text().splitlines()
        self.assertEqual(
            [json.loads(row)["ns"] for row in raw], [100, 49, 50, 99, 800, 500]
        )
        row = (self.run_dir / "summary.tsv").read_text().splitlines()[-1]
        self.assertEqual(
            row, "strict\t100\t50\t2.00x\t-25.00%\t-2.00%\t200\t150\t100\t98"
        )

    def test_thresholds_use_unrounded_time_and_each_memory_metric(self):
        before = {"ns": 3999, "rss": 200000, "footprint": 300000}
        for metric in ("ns", "rss", "footprint"):
            after = dict(before, ns=1999)
            after[metric] += 1
            with patch.dict(
                bench["compare"].__globals__,
                measure=Mock(side_effect=[before, after]),
            ):
                misses = bench["compare"](self.run_dir, {"queue": "queue_paths"}, 1)
            self.assertEqual(len(misses), 1, metric)
            self.assertIn("queue", misses[0])
            self.assertTrue((self.run_dir / "summary.tsv").is_file())

    def test_missing_or_zero_measurements_do_not_become_successes(self):
        measure = bench["measure"]
        for ns, stderr, key in [
            ("0", "", "ns"),
            ("2", "", "rss"),
            ("2", "1 maximum resident set size", "footprint"),
        ]:
            sample = subprocess.CompletedProcess([], 0, f"sample {ns}", stderr)
            with (
                patch.object(subprocess, "run", return_value=sample),
                self.assertRaisesRegex(ValueError, key),
            ):
                measure(Path("hot_paths"), "sample", self.run_dir)

    def test_compatibility_changes_only_apply_to_the_expected_examples(self):
        for package, (binary, _) in bench["SUITES"].items():
            file = (
                bench["ROOT"]
                / "crates"
                / f"meowoo-{package}"
                / "examples"
                / f"{binary}.rs"
            )
            original = file.read_text()
            old = bench["original_api"](original)
            self.assertEqual(
                old.split("fn main()")[-1].count("measure("),
                original.split("fn main()")[-1].count("measure("),
            )
            if package == "model":
                self.assertIn("state.resolved_today_split()", old)
                self.assertNotIn("state.split_for_display(", old)
            elif package == "core-manager":
                self.assertIn("config_gen::normalize_profile_content(input)", old)
                self.assertNotIn("config_gen::Profile::parse(input)", old)
                self.assertEqual(
                    old.split("fn main()")[-1], original.split("fn main()")[-1]
                )
            else:
                self.assertEqual(old, original)


if __name__ == "__main__":
    unittest.main()
