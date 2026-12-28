# /// script
# requires-python = ">=3.10"
# ///
"""Compare this checkout with the pre-refactor commit on macOS, entirely offline."""

import argparse
import json
import os
import re
import subprocess
import tempfile
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parents[1]
BASE = "548a371510eef718fac6f12c0dfa450a324d1537"
SUITES = {
    "model": (
        "hot_paths",
        (
            "overview split sample hosts ledger groups rules quick cycle calibration "
            "nodes regions rates routing names history domain app rule node"
        ),
    ),
    "core-manager": ("profile_paths", "profile links strict helper nodes512 duplicate"),
    "ipc": ("queue_paths", "queue"),
    "tray": ("tray_paths", "active inactive ordered shuffled"),
}
FIXTURES = {"strict", "helper", "duplicate"}


def original_api(code):
    """Adapt only the calls that did not exist before. Compare outputs before timing."""
    if "config_gen::Profile::parse(input)" in code:
        start = code.index("    let (mut profile, count) =")
        end = code.index("\n}", start)
        return (
            code[:start]
            + """    let (profile, count) = config_gen::normalize_profile_content(input)?;
    let config = config_gen::build_runtime_config_with_overlay_and_system_hosts(
        settings, OutboundMode::Rule, false, Some(&profile), None, hosts
    )?;
    Ok((profile, count, config))"""
            + code[end:]
        )
    return code.replace(
        "state.split_for_display(StatsRange::Today, rank)",
        "state.resolved_today_split()",
    ).replace("StatsRange, StatsRankDimension", "StatsRankDimension")


def build(checkout, suites, output):
    env = os.environ.copy()
    for key in (
        "CARGO_BUILD_TARGET_DIR",
        "MEOWOO_APP_UPDATE_PRIVATE_KEY",
        "MEOW_APP_UPDATE_PRIVATE_KEY",
    ):
        env.pop(key, None)
    target = checkout / "target"
    env.update(
        CARGO_TARGET_DIR=str(target),
        CARGO_BUILD_BUILD_DIR=str(target / "worktrees/{workspace-path-hash}"),
        CARGO_PROFILE_RELEASE_DEBUG="1",
        CARGO_PROFILE_RELEASE_STRIP="false",
        RUSTC_WRAPPER="",
        RUSTC_WORKSPACE_WRAPPER="",
    )
    command = ["cargo", "build", "--release", "--locked", "--offline"]
    for package in suites:
        command.extend(["-p", f"meowoo-{package}", "--example", SUITES[package][0]])
    subprocess.run(command, cwd=checkout, env=env, check=True)
    output.mkdir()
    for package in suites:
        name = SUITES[package][0]
        (output / name).write_bytes((target / "release/examples" / name).read_bytes())
        (output / name).chmod(0o700)


def prepare(run, suites):
    with tempfile.TemporaryDirectory(dir=run) as directory:
        base = Path(directory)
        tar = subprocess.check_output(["git", "archive", BASE], cwd=ROOT)
        subprocess.run(["tar", "-xf", "-"], input=tar, cwd=base, check=True)
        for package in suites:
            name = SUITES[package][0]
            path = Path(f"crates/meowoo-{package}/examples/{name}.rs")
            (base / path).parent.mkdir(parents=True, exist_ok=True)
            (base / path).write_text(original_api((ROOT / path).read_text()))
        build(base, suites, run / "before")
    build(ROOT, suites, run / "after")


def verify(run, binary, option, name):
    samples = [
        subprocess.check_output([run / version / binary, option])
        for version in ("before", "after")
    ]
    if samples[0] != samples[1]:
        for version, data in zip(("before", "after"), samples):
            (run / version / name).write_bytes(data)
        raise ValueError(f"Different outputs for {binary} {option}. See {run}")
    if not samples[0]:
        raise ValueError(f"Missing output for {binary} {option}")
    (run / name).write_bytes(samples[0])
    print(f"{name} matched ({len(samples[0])} bytes)", flush=True)


def measure(exe, case, run):
    argv = ["/usr/bin/time", "-l", exe, case]
    if case in FIXTURES:
        argv.append(run / f"{case}-input")
    sample = subprocess.run(argv, capture_output=True, check=True, text=True)
    markers = {
        "ns": (sample.stdout, rf"^{case} (\d+)$"),
        "rss": (sample.stderr, r"(\d+)\s+maximum resident set size"),
        "footprint": (sample.stderr, r"(\d+)\s+peak memory footprint"),
    }
    result = {}
    for key, (text, pattern) in markers.items():
        match = re.search(pattern, text, re.MULTILINE)
        if not match:
            raise ValueError(f"No {key} for {exe} {case} in {text!r}")
        result[key] = int(match[1])
        if not result[key]:
            raise ValueError(f"Zero {key} for {exe} {case}")
    return result


def compare(run, jobs, rounds):
    versions = ("before", "after")
    samples = {(case, v): [] for case in jobs for v in versions}
    with (run / "samples.jsonl").open("w") as log:
        for i in range(rounds):
            for case, binary in jobs.items():
                for v in versions[::-1] if i % 2 else versions:
                    sample = measure(run / v / binary, case, run)
                    samples[case, v].append(sample)
                    print(
                        json.dumps(dict(case=case, version=v, round=i + 1, **sample)),
                        file=log,
                        flush=True,
                    )
            print(f"Round {i + 1}/{rounds}", flush=True)
    rows = [
        (
            "case\tbefore_ns\tafter_ns\tspeedup\tfootprint_change\trss_change"
            "\tbefore_footprint\tafter_footprint\tbefore_rss\tafter_rss"
        )
    ]
    misses = []

    def pair(case, metric):
        return tuple(median(row[metric] for row in samples[case, v]) for v in versions)

    for case in jobs:
        a, b = pair(case, "ns")
        left, right = pair(case, "footprint")
        old, new = pair(case, "rss")
        if a < 2 * b:
            misses.append(f"{case} took {b} ns, above half of {a} ns")
        if right > left or new > old:
            misses.append(
                f"{case} peak footprint {left} -> {right} B, RSS {old} -> {new} B"
            )
        rows.append(
            f"{case}\t{a}\t{b}\t{a / b:.2f}x\t{right / left - 1:+.2%}\t{new / old - 1:+.2%}"
            f"\t{left}\t{right}\t{old}\t{new}"
        )
    report = "\n".join(rows)
    (run / "summary.tsv").write_text(report + "\n")
    print(report)
    return misses


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rounds", type=int, default=11)
    parser.add_argument(
        "--check",
        action="store_true",
        help="require 2x throughput and no increase in either median peak memory measurement",
    )
    parser.add_argument("cases", nargs="*", help="workload names, default all")
    options = parser.parse_args()
    if options.rounds < 1:
        parser.error("Expected a positive round count")
    available = {
        case: pkg for pkg, (_, cases) in SUITES.items() for case in cases.split()
    }
    if unknown := set(options.cases).difference(available):
        parser.error(
            f"Unknown workload(s) {sorted(unknown)}. Choose from {list(available)}"
        )
    jobs = {key: SUITES[available[key]][0] for key in options.cases or available}
    target = ROOT / "target"
    target.mkdir(exist_ok=True)
    run = Path(tempfile.mkdtemp(dir=target, prefix="bench-"))
    print(f"Recording results in {run}", flush=True)
    prepare(run, sorted({available[key] for key in jobs}))
    for binary in sorted(set(jobs.values())):
        verify(run, binary, "--dump", f"{binary}.out")
    for case in sorted(FIXTURES.intersection(jobs)):
        verify(run, jobs[case], f"--{case}-input", f"{case}-input")
    misses = compare(run, jobs, options.rounds)
    if options.check and misses:
        raise SystemExit("\n".join(misses))


if __name__ == "__main__":
    main()
