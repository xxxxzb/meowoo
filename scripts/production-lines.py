# /// script
# requires-python = ">=3.10"
# dependencies = ["tree-sitter==0.27.0", "tree-sitter-rust==0.24.2"]
# ///
"""Measure Rust production source with uv run scripts/production-lines.py [checkout]."""

import argparse
import json
import os
import re
import subprocess
import tempfile
from collections import defaultdict
from dataclasses import dataclass
from pathlib import Path

import tree_sitter_rust
from tree_sitter import Language, Parser

PARSER = Parser(Language(tree_sitter_rust.language()))
TEST = re.compile(
    rb"#\[(?:cfg\((?:test|all\(test,.*\))\)|(?:tokio::)?test(?:\(.*\))?)\]"
)


def production(path):
    source = path.read_bytes()
    tree = PARSER.parse(source)
    if tree.root_node.has_error:
        raise ValueError(f"Cannot parse {path}")
    excluded = set()
    visible = bytearray(source)
    stack = [tree.root_node]
    while stack:
        node = stack.pop()
        if node.type in ("line_comment", "block_comment"):
            visible[node.start_byte : node.end_byte] = re.sub(
                rb"[^\n]", b" ", node.text
            )
        elif node.type == "attribute_item" and TEST.fullmatch(
            b"".join(node.text.split())
        ):
            sibling = node.next_named_sibling
            while sibling and sibling.type in (
                "attribute_item",
                "line_comment",
                "block_comment",
            ):
                sibling = sibling.next_named_sibling
            if not sibling:
                raise ValueError(f"Missing item after test attribute in {path}")
            excluded.update(range(node.start_point.row, sibling.end_point.row + 1))
        else:
            stack.extend(node.named_children)
    lines = visible.split(b"\n")
    if not lines[-1]:
        lines.pop()
    physical = set(range(len(lines))) - excluded
    code = {n + 1 for n in physical if lines[n].strip()}
    return len(physical), code


def files(root):
    yield from sorted(root.glob("crates/*/build.rs"))
    for path in sorted(root.glob("crates/*/src/**/*.rs")):
        if not {"tests", "page_regression_tests"}.intersection(
            path.relative_to(root).with_suffix("").parts
        ):
            yield path


def covered_lines(report):
    """Index instrumented lines by repository path, independent of build directory."""
    result = defaultdict(dict)
    rows = None
    with report.open() as data:
        for line in data:
            if line.startswith("SF:"):
                path = Path(line[3:].strip())
                parts = path.parts
                rows = None
                for i in range(len(parts) - 3, -1, -1):
                    if parts[i] == "crates" and parts[i + 2] in ("src", "build.rs"):
                        rows = result[Path(*parts[i:])]
                        break
            elif line.startswith("end_of_record"):
                rows = None
            elif rows is not None and line.startswith("DA:"):
                n, count = map(int, line[3:].split(",")[:2])
                rows[n] = rows.get(n, False) or count > 0
    return result


def measure(root):
    """Run workspace tests under LLVM instrumentation in an isolated Cargo target."""
    root = root.resolve()
    target = root / "target/coverage"
    target.mkdir(exist_ok=True, parents=True)
    run = Path(tempfile.mkdtemp(dir=target, prefix="run-"))
    raw = run / "raw"
    raw.mkdir()
    wrapper = Path(__file__).resolve().with_name("coverage-rustc.sh")
    env = dict(
        os.environ,
        CARGO_TARGET_DIR=str(target),
        CARGO_BUILD_BUILD_DIR=str(target / "worktrees/{workspace-path-hash}"),
        CARGO_PROFILE_TEST_DEBUG="1",
        RUSTC_WRAPPER="",
        RUSTC_WORKSPACE_WRAPPER=str(wrapper),
        LLVM_PROFILE_FILE=str(raw / "%m-%p.profraw"),
    )
    for name in (
        "CARGO_BUILD_TARGET_DIR",
        "MEOWOO_APP_UPDATE_PRIVATE_KEY",
        "MEOW_APP_UPDATE_PRIVATE_KEY",
    ):
        env.pop(name, None)
    log = run / "test.jsonl"
    print(f"Test log at {log}", flush=True)
    with log.open("w") as stream:
        subprocess.run(
            [
                "cargo",
                "test",
                "--workspace",
                "--locked",
                "--no-fail-fast",
                "--message-format=json",
                "--",
                "--test-threads=3",
            ],
            cwd=root,
            env=env,
            stdout=stream,
            check=True,
        )
    objects = set()
    with log.open() as stream:
        for row in stream:
            if row.startswith("test result:"):
                print(row.strip())
            if not row.startswith('{"reason":'):
                continue
            msg = json.loads(row)
            if (
                msg["reason"] == "compiler-artifact"
                and msg.get("executable")
                and "example" not in msg["target"]["kind"]
            ):
                objects.add(msg["executable"])
    if not objects or not any(raw.glob("*.profraw")):
        raise RuntimeError(f"missing instrumented executables or profiles in {run}")
    profile = run / "merged.profdata"
    subprocess.run(
        ["llvm-profdata", "merge", "-sparse", raw, "-o", profile], check=True
    )
    first, *others = sorted(objects)
    report = run / "lines.lcov"
    with report.open("w") as output:
        subprocess.run(
            [
                "llvm-cov",
                "export",
                "--format=lcov",
                "--skip-functions",
                "--skip-expansions",
                "-instr-profile",
                profile,
                first,
                *["-object=" + path for path in others],
                root / "crates",
            ],
            stdout=output,
            check=True,
        )
    print(f"LCOV at {report}")
    return report


@dataclass
class Counts:
    physical: int = 0
    code: int = 0
    hits: int = 0
    lines: int = 0

    @property
    def coverage(self):
        return f"{self.hits / self.lines:.4%}" if self.lines else "n/a"


def summarize(root, report):
    covered = covered_lines(report) if report else {}
    result = defaultdict(Counts)
    for path in files(root):
        physical, code = production(path)
        rel = path.relative_to(root)
        lines = covered.get(rel, {})
        measured = code.intersection(lines)
        hits = sum(lines[n] for n in measured)
        for key in (rel, rel.parts[1], "total"):
            counts = result[key]
            counts.physical += physical
            counts.code += len(code)
            counts.hits += hits
            counts.lines += len(measured)
    if not result["total"].code:
        raise ValueError(f"No Rust production source in {root}")
    if report and not result["total"].lines:
        raise ValueError(f"No matching production lines in {report}")
    return dict(result)


def regressions(before, after):
    old, new = before["total"].code, after["total"].code
    if not 70 * old <= 100 * new <= 75 * old:
        yield f"Production code reduction {old} -> {new} is outside 25–30%"
    for key, a in before.items():
        if key not in after:
            if isinstance(key, str):
                yield f"Missing crate {key}"
            continue
        b = after[key]
        if a.lines and (not b.lines or b.hits * a.lines < a.hits * b.lines):
            yield f"{key} coverage {a.hits}/{a.lines} -> {b.hits}/{b.lines}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("checkout", nargs="?", type=Path, default=Path("."))
    coverage = parser.add_mutually_exclusive_group()
    coverage.add_argument(
        "--measure",
        action="store_true",
        help="run cargo test using matching llvm-profdata and llvm-cov on PATH",
    )
    coverage.add_argument(
        "--lcov", type=Path, help="LLVM LCOV export for this checkout"
    )
    parser.add_argument(
        "--check-against",
        type=Path,
        nargs=2,
        metavar=("CHECKOUT", "LCOV"),
        help="check 25–30%% code reduction and coverage by workspace, crate and shared file",
    )
    args = parser.parse_args()
    if args.check_against and not (args.measure or args.lcov):
        parser.error("--check-against needs --measure or --lcov")
    try:
        before = summarize(*args.check_against) if args.check_against else None
        report = measure(args.checkout) if args.measure else args.lcov
        after = summarize(args.checkout, report)
    except ValueError as error:
        parser.error(str(error))

    header = f"{'crate':<25} physical     code"
    print(header + ("      hits    lines   coverage" if report else ""))
    for crate in sorted(k for k in after if isinstance(k, str)):
        counts = after[crate]
        row = f"{crate:<25} {counts.physical:8} {counts.code:8}"
        if report:
            row += f"  {counts.hits:8} {counts.lines:8} {counts.coverage:>10}"
        print(row)
    if before:
        reduction = 1 - after["total"].code / before["total"].code
        print(f"Production code reduction {reduction:.4%}")
        errors = list(regressions(before, after))
        if errors:
            raise SystemExit("\n".join(errors))


if __name__ == "__main__":
    main()
