#!/usr/bin/env python3
"""Measure a synthetic Rust server and its ACP helpers on macOS.

Uses footprint's multi-process summary to avoid adding shared pages repeatedly.
The release-built test fixture embeds the real server but also a test harness;
it does not represent the native launcher, normal Chrome, or a real agent.
"""

import argparse
import ctypes
import hashlib
import json
import os
import platform
import re
import select
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from bench_supervisor_idle import Timebase, read_usage

ROOT = Path(__file__).resolve().parent.parent
TARGET = (ROOT / "target").resolve()


def local_executable(path):
    path = path.resolve(strict=True)
    if (
        not path.is_relative_to(TARGET)
        or not path.is_file()
        or not os.access(path, os.X_OK)
    ):
        raise ValueError("the fixture and supervisor must be local built executables")
    return path


def proc_path(libc, pid):
    buffer = ctypes.create_string_buffer(4096)
    size = libc.proc_pidpath(pid, buffer, len(buffer))
    if size <= 0:
        raise OSError(ctypes.get_errno(), "could not inspect process executable")
    return Path(os.fsdecode(buffer.value)).resolve(strict=True)


def parent_pid(pid):
    result = subprocess.run(
        ["/bin/ps", "-o", "ppid=", "-p", str(pid)],
        capture_output=True,
        text=True,
        timeout=5,
        check=True,
    )
    text = result.stdout.strip()
    if not text.isdecimal() or int(text) <= 1:
        raise RuntimeError("process parent was not available")
    return int(text)


def wait_ready(process):
    output = bytearray()
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if process.poll() is not None:
            raise RuntimeError("synthetic fixture exited before readiness")
        readable, _, _ = select.select(
            [process.stdout], [], [], max(0, min(0.5, deadline - time.monotonic()))
        )
        if not readable:
            continue
        chunk = os.read(process.stdout.fileno(), 4096)
        if not chunk:
            raise RuntimeError("synthetic fixture closed its output")
        output.extend(chunk)
        if len(output) > 65_536:
            raise RuntimeError("unexpected fixture output")
        match = re.search(rb"ACPBENCH_READY=(\{[^\r\n]*\})\r?\n", output)
        if match:
            value = json.loads(match.group(1))
            if (
                set(value) != {"serverPid", "agentPid"}
                or value["serverPid"] != process.pid
            ):
                raise RuntimeError("unexpected fixture identity")
            if not isinstance(value["agentPid"], int) or value["agentPid"] <= 1:
                raise RuntimeError("invalid synthetic agent identity")
            return value["agentPid"]
    raise RuntimeError("synthetic fixture readiness timed out")


def footprint(pids):
    arguments = ["/usr/bin/footprint", "--noCategories", "-f", "bytes"]
    for pid in pids.values():
        arguments.extend(["-p", str(pid)])
    result = subprocess.run(
        arguments, capture_output=True, text=True, timeout=20, check=True
    )
    return parse_footprint(result.stdout, pids)


def parse_footprint(output, pids):
    entries = re.findall(r"\[(\d+)\]:[^\n]*Footprint: (\d+) B", output)
    values = {int(pid): int(value) for pid, value in entries}
    summary = re.findall(r"^Summary Footprint: (\d+) B$", output, re.MULTILINE)
    if (
        len(entries) != len(pids)
        or len(values) != len(pids)
        or set(values) != set(pids.values())
        or len(summary) != 1
    ):
        raise RuntimeError("footprint did not report the expected process set")
    return {
        "deduplicated_bytes": int(summary[0]),
        "individual_bytes": {key: values[pid] for key, pid in pids.items()},
    }


def host_property(name):
    return subprocess.check_output(
        ["/usr/sbin/sysctl", "-n", name], text=True, timeout=5
    ).strip()


def run(fixture, supervisor, node, seconds):
    if sys.platform != "darwin":
        raise RuntimeError("measurement requires macOS")
    fixture, supervisor = local_executable(fixture), local_executable(supervisor)
    node = node.resolve(strict=True)
    if not node.is_file() or not os.access(node, os.X_OK):
        raise ValueError("synthetic Node executable unavailable")
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    libc.proc_pidpath.argtypes = [ctypes.c_int, ctypes.c_void_p, ctypes.c_uint32]
    libc.proc_pidpath.restype = ctypes.c_int
    libc.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
    libc.proc_pid_rusage.restype = ctypes.c_int
    libc.mach_timebase_info.argtypes = [ctypes.POINTER(Timebase)]
    libc.mach_timebase_info.restype = ctypes.c_int
    timebase = Timebase()
    if libc.mach_timebase_info(ctypes.byref(timebase)) != 0 or not timebase.denom:
        raise RuntimeError("Mach timebase unavailable")

    with tempfile.TemporaryDirectory(prefix="acp-managed-idle-") as temporary:
        environment = {
            "PATH": os.pathsep.join([str(node.parent), "/usr/bin", "/bin"]),
            "TMPDIR": temporary,
            "ACP_TEST_NODE": str(node),
        }
        process = subprocess.Popen(
            [
                str(fixture),
                "--ignored",
                "--exact",
                "managed_idle_fixture",
                "--nocapture",
            ],
            cwd=temporary,
            env=environment,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
        )
        try:
            agent = wait_ready(process)
            manager = parent_pid(agent)
            guard = os.getpgid(agent)
            pids = {
                "server_fixture": process.pid,
                "supervisor": manager,
                "group_guard": guard,
            }
            if (
                len(set([*pids.values(), agent])) != 4
                or parent_pid(manager) != process.pid
                or parent_pid(guard) != manager
                or os.getpgid(guard) != guard
                or proc_path(libc, process.pid) != fixture
                or proc_path(libc, manager) != supervisor
                or proc_path(libc, guard) != supervisor
                or proc_path(libc, agent) != node
            ):
                raise RuntimeError("synthetic process hierarchy was not confirmed")
            all_pids = {**pids, "synthetic_agent": agent}
            time.sleep(2)
            started = time.monotonic()
            initial = {key: read_usage(libc, pid) for key, pid in all_pids.items()}
            peaks = {key: item.phys_footprint for key, item in initial.items()}
            last = initial
            measurements = [footprint(pids)]
            while time.monotonic() - started < seconds:
                time.sleep(max(0, min(5, seconds - (time.monotonic() - started))))
                last = {key: read_usage(libc, pid) for key, pid in all_pids.items()}
                for key, item in last.items():
                    if item.proc_start_abstime != initial[key].proc_start_abstime:
                        raise RuntimeError("process identity changed during sampling")
                    peaks[key] = max(peaks[key], item.phys_footprint)
                measurements.append(footprint(pids))
            elapsed = time.monotonic() - started
            if parent_pid(agent) != manager or parent_pid(guard) != manager:
                raise RuntimeError(
                    "synthetic process hierarchy changed during sampling"
                )
            cpu = {}
            for key in all_pids:
                ticks = (last[key].user_time + last[key].system_time) - (
                    initial[key].user_time + initial[key].system_time
                )
                if ticks < 0:
                    raise RuntimeError("CPU counter moved backwards")
                cpu[key] = round(
                    ticks * timebase.numer / timebase.denom / (elapsed * 1e9) * 100, 4
                )
            return {
                "scope": "release test fixture with Rust server and managed synthetic ACP; no browser or native launcher",
                "os": platform.mac_ver()[0],
                "architecture": platform.machine(),
                "cpu": host_property("machdep.cpu.brand_string"),
                "memory_bytes": int(host_property("hw.memsize")),
                "fixture_sha256": hashlib.sha256(fixture.read_bytes()).hexdigest(),
                "supervisor_sha256": hashlib.sha256(
                    supervisor.read_bytes()
                ).hexdigest(),
                "duration_seconds": round(elapsed, 3),
                "samples": len(measurements),
                "model_requests": 0,
                "management_deduplicated_footprint_bytes": {
                    "initial": measurements[0]["deduplicated_bytes"],
                    "last": measurements[-1]["deduplicated_bytes"],
                    "sampled_peak": max(
                        item["deduplicated_bytes"] for item in measurements
                    ),
                },
                "individual_sampled_peak_ledger_bytes": peaks,
                "cpu_percent_one_core": cpu,
                "limitations": "footprint multi-process dirty-memory summary; release test harness included; native launcher, Chrome, real CLI and model excluded; not release acceptance",
            }
        finally:
            if process.stdin:
                try:
                    process.stdin.write(b"stop\n")
                    process.stdin.flush()
                except BrokenPipeError:
                    pass
                process.stdin.close()
            try:
                status = process.wait(timeout=10)
            except subprocess.TimeoutExpired:
                process.send_signal(signal.SIGTERM)
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
                raise RuntimeError("synthetic fixture did not stop normally")
            finally:
                if process.stdout:
                    process.stdout.close()
            if status != 0:
                raise RuntimeError("synthetic fixture cleanup failed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture", type=Path, required=True)
    parser.add_argument("--supervisor", type=Path, required=True)
    parser.add_argument("--node", type=Path, required=True)
    parser.add_argument("--seconds", type=int, default=60, choices=range(60, 121))
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        result = run(args.fixture, args.supervisor, args.node, args.seconds)
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | getattr(os, "O_NOFOLLOW", 0)
        descriptor = os.open(args.output, flags, 0o600)
        with os.fdopen(descriptor, "w", encoding="utf-8") as output:
            json.dump(result, output, indent=2, ensure_ascii=False)
            output.write("\n")
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError):
        print(
            "Managed idle measurement failed; no result was written.", file=sys.stderr
        )
        return 1
    print(
        "Managed idle measurement completed with synthetic data; see the result for its scope."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
