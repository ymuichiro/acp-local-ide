#!/usr/bin/env python3
"""Measure only the two macOS ACP helpers with an isolated fake agent.

This does not launch Chrome or the application server. Per-process physical
footprints must not be treated as a deduplicated total for an application.
"""

import argparse
import ctypes
import json
import os
import platform
import re
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path


class RUsageV0(ctypes.Structure):
    _fields_ = [("uuid", ctypes.c_uint8 * 16)] + [
        (field, ctypes.c_uint64)
        for field in (
            "user_time",
            "system_time",
            "pkg_idle_wkups",
            "interrupt_wkups",
            "pageins",
            "wired_size",
            "resident_size",
            "phys_footprint",
            "proc_start_abstime",
            "proc_exit_abstime",
        )
    ]


class Timebase(ctypes.Structure):
    _fields_ = [("numer", ctypes.c_uint32), ("denom", ctypes.c_uint32)]


def read_usage(libc, pid):
    usage = RUsageV0()
    if libc.proc_pid_rusage(pid, 0, ctypes.byref(usage)) != 0:
        raise OSError(ctypes.get_errno(), "proc_pid_rusage failed")
    return usage


def run(binary, duration):
    root = Path(__file__).resolve().parent.parent
    binary = binary.resolve(strict=True)
    if (
        sys.platform != "darwin"
        or not binary.is_relative_to((root / "target").resolve())
        or not binary.is_file()
        or not os.access(binary, os.X_OK)
    ):
        raise RuntimeError("a local macOS supervisor binary is required")
    node = shutil.which("node")
    if not node:
        raise RuntimeError("Node is required for the synthetic agent")
    cpu = subprocess.run(
        ["/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string"],
        capture_output=True,
        text=True,
        timeout=5,
        check=True,
    ).stdout.strip()
    memory = subprocess.run(
        ["/usr/sbin/sysctl", "-n", "hw.memsize"],
        capture_output=True,
        text=True,
        timeout=5,
        check=True,
    ).stdout.strip()
    if not re.fullmatch(r"[A-Za-z0-9 ()-]{1,128}", cpu) or not memory.isdecimal():
        raise RuntimeError("benchmark host metadata unavailable")
    fixture = (root / "test" / "fake-copilot.mjs").resolve(strict=True)
    libc = ctypes.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
    libc.proc_pid_rusage.argtypes = [ctypes.c_int, ctypes.c_int, ctypes.c_void_p]
    libc.proc_pid_rusage.restype = ctypes.c_int
    libc.mach_timebase_info.argtypes = [ctypes.POINTER(Timebase)]
    libc.mach_timebase_info.restype = ctypes.c_int
    timebase = Timebase()
    if libc.mach_timebase_info(ctypes.byref(timebase)) != 0 or not timebase.denom:
        raise RuntimeError("Mach timebase unavailable")

    with tempfile.TemporaryDirectory(prefix="acp-supervisor-idle-") as temporary:
        control, inherited = socket.socketpair()
        control.settimeout(5)
        environment = {
            "HOME": temporary,
            "TMPDIR": temporary,
            "PATH": os.pathsep.join(
                [str(Path(node).resolve().parent), "/usr/bin", "/bin"]
            ),
            "FAKE_IGNORE_EOF": "1",
            "ACP_LOCAL_IDE_SUPERVISOR_FD": str(inherited.fileno()),
        }
        process = None
        agent_pid = None
        agent_group = None
        try:
            process = subprocess.Popen(
                [str(binary), "--internal-acp-supervisor", node, str(fixture)],
                cwd=temporary,
                env=environment,
                stdin=subprocess.PIPE,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                pass_fds=(inherited.fileno(),),
                start_new_session=True,
            )
            inherited.close()
            response = b""
            while len(response) < 5:
                chunk = control.recv(5 - len(response))
                if not chunk:
                    raise RuntimeError("supervisor handshake ended early")
                response += chunk
            agent_pid = int.from_bytes(response[1:], "big")
            if response[0] != 0 or agent_pid <= 1:
                raise RuntimeError("supervisor could not start synthetic agent")
            agent_group = os.getpgid(agent_pid)
            if (
                agent_group <= 1
                or agent_group in {os.getpgrp(), process.pid, agent_pid}
                or os.getpgid(process.pid) != process.pid
                or os.getpgid(agent_group) != agent_group
            ):
                raise RuntimeError("private process groups were not confirmed")
            pids = {
                "supervisor": process.pid,
                "group_guard": agent_group,
                "synthetic_agent": agent_pid,
            }
            time.sleep(2)
            started = time.monotonic()
            initial = {key: read_usage(libc, pid) for key, pid in pids.items()}
            peaks = {key: item.phys_footprint for key, item in initial.items()}
            last = initial
            samples = 1
            while time.monotonic() - started < duration:
                time.sleep(max(0, min(5, duration - (time.monotonic() - started))))
                last = {key: read_usage(libc, pid) for key, pid in pids.items()}
                for key, item in last.items():
                    if item.proc_start_abstime != initial[key].proc_start_abstime:
                        raise RuntimeError("sampled process identity changed")
                    peaks[key] = max(peaks[key], item.phys_footprint)
                samples += 1
            elapsed = time.monotonic() - started
            results = {}
            for key in pids:
                ticks = (last[key].user_time + last[key].system_time) - (
                    initial[key].user_time + initial[key].system_time
                )
                if ticks < 0:
                    raise RuntimeError("CPU counter moved backwards")
                cpu_ns = ticks * timebase.numer / timebase.denom
                results[key] = {
                    "physical_footprint_start_bytes": initial[key].phys_footprint,
                    "physical_footprint_last_bytes": last[key].phys_footprint,
                    "physical_footprint_sampled_peak_bytes": peaks[key],
                    "cpu_percent_one_core": round(cpu_ns / (elapsed * 1e9) * 100, 4),
                }
            return {
                "os": platform.mac_ver()[0],
                "arch": platform.machine(),
                "cpu": cpu,
                "memory_bytes": int(memory),
                "duration_seconds": round(elapsed, 3),
                "samples": samples,
                "model_requests": 0,
                "results": results,
                "limitations": "per-process footprint; server, Chrome and real CLI excluded; do not sum as unique memory",
            }
        finally:
            inherited.close()
            if process is not None and process.stdin is not None:
                process.stdin.close()
            control.close()
            if process is not None:
                try:
                    process.wait(timeout=5)
                except subprocess.TimeoutExpired:
                    # This is our direct child. Its own group guard receives EOF.
                    process.kill()
                    process.wait(timeout=5)
                if process.returncode != 0:
                    raise RuntimeError("supervisor cleanup was not confirmed")
            if agent_pid is not None:
                try:
                    if os.getpgid(agent_pid) == agent_group:
                        raise RuntimeError("synthetic agent cleanup was not confirmed")
                except ProcessLookupError:
                    pass


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--seconds", type=int, default=60, choices=range(60, 121))
    args = parser.parse_args()
    try:
        with args.output.open("x", encoding="utf-8") as destination:
            result = run(args.binary, args.seconds)
            json.dump(result, destination, indent=2)
            destination.write("\n")
    except (OSError, RuntimeError, ValueError):
        print("Idle measurement failed; no conclusions can be drawn.", file=sys.stderr)
        return 1
    print("Idle measurement finished; only aggregate metadata was recorded.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
