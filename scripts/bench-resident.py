# /// script
# requires-python = ">=3.10"
# ///
"""Compare isolated release daemons while repeatedly opening real windows on macOS."""

import argparse
import contextlib
import ctypes
import json
import os
import socket
import stat
import subprocess
import sys
import tempfile
import time
from pathlib import Path
from statistics import median

ROOT = Path(__file__).resolve().parents[1]
PAGES = [
    "Settings",
    "Stats",
    "Rules",
    "Logs",
    "Connections",
    "Proxies",
    "Dns",
    "Overview",
]
METRICS = ("physical", "rss", "cpu_ticks", "peak_physical")


class Usage(ctypes.Structure):
    _fields_ = [("ri_uuid", ctypes.c_uint8 * 16)] + [
        (name, ctypes.c_uint64)
        for name in [
            "ri_user_time",
            "ri_system_time",
            "ri_pkg_idle_wkups",
            "ri_interrupt_wkups",
            "ri_pageins",
            "ri_wired_size",
            "ri_resident_size",
            "ri_phys_footprint",
            "ri_proc_start_abstime",
            "ri_proc_exit_abstime",
            "ri_child_user_time",
            "ri_child_system_time",
            "ri_child_pkg_idle_wkups",
            "ri_child_interrupt_wkups",
            "ri_child_pageins",
            "ri_child_elapsed_abstime",
            "ri_diskio_bytesread",
            "ri_diskio_byteswritten",
            "ri_cpu_time_qos_default",
            "ri_cpu_time_qos_maintenance",
            "ri_cpu_time_qos_background",
            "ri_cpu_time_qos_utility",
            "ri_cpu_time_qos_legacy",
            "ri_cpu_time_qos_user_initiated",
            "ri_cpu_time_qos_user_interactive",
            "ri_billed_system_time",
            "ri_serviced_system_time",
            "ri_logical_writes",
            "ri_lifetime_max_phys_footprint",
            "ri_instructions",
            "ri_cycles",
            "ri_billed_energy",
            "ri_serviced_energy",
            "ri_interval_max_phys_footprint",
            "ri_runnable_time",
        ]
    ]


def sampler():
    read = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True).proc_pid_rusage
    read.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.POINTER(Usage)]
    read.restype = ctypes.c_int

    def sample(daemon):
        if daemon.poll() is not None:
            raise RuntimeError("daemon exited during measurement")
        r = Usage()
        if read(daemon.pid, 4, ctypes.byref(r)):
            raise OSError(ctypes.get_errno(), "proc_pid_rusage")
        if not (
            r.ri_resident_size
            and 0 < r.ri_phys_footprint <= r.ri_lifetime_max_phys_footprint
        ):
            raise RuntimeError("invalid process memory sample")
        return [
            r.ri_phys_footprint,
            r.ri_resident_size,
            r.ri_user_time + r.ri_system_time,
            r.ri_lifetime_max_phys_footprint,
        ]

    return sample


def environment(scratch, core):
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        port = sock.getsockname()[1]
    env = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("MEOW_", "MEOWOO_", "TOKIO_", "DYLD_"))
    }
    env.update(
        HOME=scratch,
        TMPDIR=scratch,
        MEOWOO_DATA_DIR=scratch,
        MEOWOO_MIXED_PORT=str(port),
        MEOWOO_DEV="1",
        MEOWOO_NO_TRAY="1",
        MEOWOO_NO_SYSPROXY="1",
        MEOWOO_CORE_BINARY=str(core),
    )
    return env


def window(binary, sock, page, env, out, log):
    script, tree = out / "script.json", out / "tree.json"
    script.write_text(
        json.dumps(
            [
                {"t": 0.115, "type": "tap", "key": "nav-" + page},
                {"t": 0.4, "type": "mark", "name": "end"},
            ]
        )
    )
    tree.unlink(missing_ok=True)
    subprocess.run(
        [
            binary,
            "--socket",
            sock,
            "--realtime",
            "--script",
            script,
            "--at",
            "mark:end",
            "--tree",
            tree,
            "--size",
            "960x640",
        ],
        check=True,
        timeout=8,
        env=env,
        stdout=log,
        stderr=subprocess.STDOUT,
    )
    pending = [json.loads(tree.read_text()).get("accessibility", {})]
    active = running = False
    while pending:
        node = pending.pop()
        active |= node.get("key") == f"page-{page}"
        running |= node.get("name") == "内核运行中"
        pending.extend(node.get("children", []))
    if not active or not running:
        raise RuntimeError(f"missing live page {page} in {tree}")


def stop(daemon):
    if daemon.poll() is not None:
        raise RuntimeError(f"daemon stopped early ({daemon.returncode})")
    daemon.terminate()
    try:
        code = daemon.wait(timeout=6)
    except subprocess.TimeoutExpired:
        daemon.kill()
        daemon.wait()
        raise
    if code:
        raise RuntimeError(f"daemon returned {code} on termination")


@contextlib.contextmanager
def private_home():
    with contextlib.ExitStack() as stack:
        for parent in (None, "/tmp"):
            home = stack.enter_context(
                tempfile.TemporaryDirectory(dir=parent, prefix="mw-")
            )
            if len(bytes(Path(home) / "controller.sock")) < 104:
                yield home
                return
        raise RuntimeError("temporary paths exceed the macOS socket limit")


def check_core(home):
    root = Path(home)
    control = root / "controller.sock"
    pid = root / "meow.pid"
    if not (
        control.is_socket()
        and not control.is_symlink()
        and pid.is_file()
        and not pid.is_symlink()
        and (text := pid.read_text().strip()).isascii()
        and text.isdecimal()
        and 1 < int(text) < 2**31
    ):
        raise RuntimeError("no live core in the isolated data directory")
    os.kill(int(text), 0)


def measure(release, core, out, count, sample):
    out.mkdir()
    rows = []
    with (
        private_home() as scratch,
        (out / "run.log").open("wb") as log,
    ):
        env = environment(scratch, core)
        sock = Path(scratch) / "ui.sock"
        daemon = subprocess.Popen(
            [release / "meowoo", "--background"],
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
        )
        try:
            deadline = time.monotonic() + 5
            while not sock.is_socket():
                if daemon.poll() is not None or time.monotonic() >= deadline:
                    raise RuntimeError(f"no private socket, inspect {out}")
                time.sleep(0.03)
            if stat.S_IMODE(sock.stat().st_mode) != 0o600 or sock.is_symlink():
                raise RuntimeError("invalid private socket")
            time.sleep(1.7)
            check_core(scratch)
            rows.append(sample(daemon))
            for i in range(count):
                window(
                    release / "meowoo-window",
                    sock,
                    PAGES[i % len(PAGES)],
                    env,
                    out,
                    log,
                )
                time.sleep(0.06)
                rows.append(sample(daemon))
            time.sleep(1)
            check_core(scratch)
            rows.append(sample(daemon))
        except BaseException:
            if daemon.poll() is None:
                stop(daemon)
            raise
        stop(daemon)
        if any(
            os.path.lexists(Path(scratch, name))
            for name in ("ui.sock", "controller.sock", "meow.pid")
        ):
            raise RuntimeError(f"stale daemon resources after shutdown, inspect {out}")
    return rows


def compare(samples, count):
    for index in sorted({0, 1, count // 2, count, count + 1}):
        for column, metric in enumerate(METRICS):
            yield (
                index,
                metric,
                *(median(rows[index][column] for rows in runs) for runs in samples),
            )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("before", type=Path)
    parser.add_argument("after", type=Path)
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--windows", type=int, default=24)
    parser.add_argument("--check", action="store_true")
    args = parser.parse_args()
    if sys.platform != "darwin" or args.rounds < 1 or args.windows < 0:
        parser.error("macOS, positive rounds and a nonnegative window count required")
    releases = (args.before.resolve(), args.after.resolve())
    for root in releases:
        for name in ("meowoo", "meowoo-window"):
            binary = root / name
            if not binary.is_file() or not os.access(binary, os.X_OK):
                parser.error(f"missing executable {binary}")
    core = subprocess.check_output(
        [ROOT / "scripts/verified-core.sh"], text=True
    ).strip()
    run = Path(tempfile.mkdtemp(dir=ROOT / "target", prefix="resident-"))
    print(run, flush=True)
    sample = sampler()
    samples = ([], [])
    for r in range(args.rounds):
        for version in (0, 1) if r % 2 == 0 else (1, 0):
            label = ("before", "after")[version]
            values = measure(
                releases[version], core, run / f"{label}-{r}", args.windows, sample
            )
            samples[version].append(values)
            (run / "samples.json").write_text(
                json.dumps(
                    {"columns": METRICS, "before": samples[0], "after": samples[1]}
                )
            )
            print(label, r, values[0], values[-1], flush=True)
    regressions = []
    with (run / "summary.tsv").open("w") as report:
        print("index\tmetric\tbefore\tafter", file=report)
        for index, metric, old, new in compare(samples, args.windows):
            print(index, metric, old, new, sep="\t", file=report)
            print(index, metric, old, new)
            if metric != "cpu_ticks" and new > old:
                regressions.append((index, metric))
    if args.check and regressions:
        raise SystemExit(f"memory regressions {regressions}")


if __name__ == "__main__":
    main()
