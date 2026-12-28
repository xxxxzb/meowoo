# /// script
# requires-python = ">=3.10"
# dependencies = ["tree-sitter==0.27.0", "tree-sitter-rust==0.24.2"]
# ///
"""Run with uv run scripts/test-production-lines.py."""

import runpy
import unittest
from pathlib import Path
from tempfile import TemporaryDirectory

metrics = runpy.run_path(str(Path(__file__).with_name("production-lines.py")))


class ProductionLines(unittest.TestCase):
    def setUp(self):
        directory = TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.source = self.root / "crates/example/src"
        self.source.mkdir(parents=True)

    def test_comments_strings_and_attributes(self):
        file = self.source / "lib.rs"
        file.write_text(
            "// comment\n\n"
            'const URL: &str = "https://example.org"; // after code\n'
            "/* start\n   end */ fn next() {}\n"
            "#[cfg(test)]\n#[allow(dead_code)]\nmod tests { fn only_here() {} }\n"
            "#[cfg(all(test, unix))]\nmod test_helpers;\n"
            "#[test]\nfn regular_test() {}\n"
            '#[tokio::test(flavor = "current_thread")]\nasync fn async_test() {}\n'
            "#[cfg(not(test))]\nfn normal() {}\n"
        )
        self.assertEqual(metrics["production"](file), (7, {3, 5, 15, 16}))

    def test_only_production_source_trees(self):
        files = [
            "build.rs",
            "src/lib.rs",
            "src/ui/view.rs",
            "src/tests.rs",
            "src/backend/tests.rs",
            "src/backend/tests/test.rs",
            "src/page_regression_tests.rs",
            "src/page_regression_tests/motion.rs",
            "examples/bench.rs",
            "tests/protocol.rs",
        ]
        for name in files:
            file = self.source.parent / name
            file.parent.mkdir(parents=True, exist_ok=True)
            file.touch()
        self.assertEqual(
            set(metrics["files"](self.root)),
            {
                self.source.parent / "build.rs",
                self.source / "lib.rs",
                self.source / "ui/view.rs",
            },
        )

    def test_lcov_unions_binary_hits_and_resets_at_the_next_record(self):
        report = self.root / "lines.lcov"
        report.write_text(
            f"SF:{self.source}/lib.rs\nDA:2,1\nDA:5,0\nend_of_record\n"
            "SF:crates/example/src/lib.rs\nDA:2,0\nDA:3,4,checksum\nend_of_record\n"
            "SF:dependencies/foreign.rs\nDA:5,1\nend_of_record\n"
        )
        self.assertEqual(
            dict(metrics["covered_lines"](report)),
            {Path("crates/example/src/lib.rs"): {2: True, 3: True, 5: False}},
        )

    def test_lcov_under_a_checkout_nested_in_crates(self):
        report = self.root / "lines.lcov"
        report.write_text(
            "SF:crates/outer/work/crates/example/build.rs\nDA:1,1\nend_of_record\n"
            "DA:2,1\nSF:work/crates/example/src/crates/mod.rs\nDA:4,0\n"
        )
        self.assertEqual(
            dict(metrics["covered_lines"](report)),
            {
                Path("crates/example/build.rs"): {1: True},
                Path("crates/example/src/crates/mod.rs"): {4: False},
            },
        )

    def test_summary_intersects_instrumented_lines_with_production_code(self):
        file = self.source / "lib.rs"
        file.write_text("// docs\nfn first() {}\n#[test]\nfn test() {}\nfn last() {}\n")
        report = self.root / "lines.lcov"
        report.write_text(f"SF:{file}\nDA:1,1\nDA:2,1\nDA:4,1\nDA:5,0\n")
        counts = metrics["summarize"](self.root, report)
        for key in ("total", "example", file.relative_to(self.root)):
            self.assertEqual(counts[key], metrics["Counts"](3, 2, 1, 2))

    def test_reduction_bounds_are_inclusive_and_do_not_round(self):
        counts = metrics["Counts"]
        check = metrics["regressions"]
        for code in (7000, 7500, 6999, 7501):
            errors = list(
                check({"total": counts(code=10000)}, {"total": counts(code=code)})
            )
            self.assertEqual(bool(errors), code in (6999, 7501))

    def test_lower_or_missing_coverage_cannot_hide_in_aggregate_gains(self):
        counts = metrics["Counts"]
        same = Path("crates/example/src/lib.rs")
        removed = Path("crates/example/src/retired.rs")
        file = counts(hits=5000000, lines=10000000)
        before = {
            "total": counts(code=100, hits=6, lines=10),
            "example": file,
            same: file,
            removed: file,
        }
        after = {
            "total": counts(code=72, hits=7, lines=10),
            "example": counts(),
            same: counts(hits=4999999, lines=10000000),
        }
        errors = list(metrics["regressions"](before, after))
        self.assertEqual(len(errors), 2)
        self.assertIn("example coverage", errors[0])
        self.assertIn(str(same), errors[1])
        del after["example"]
        self.assertIn(
            "Missing crate example", list(metrics["regressions"](before, after))
        )

    def test_syntax_errors_stop_the_count(self):
        file = self.source / "lib.rs"
        file.write_text("fn broken( {")
        with self.assertRaises(ValueError):
            metrics["production"](file)


if __name__ == "__main__":
    unittest.main()
