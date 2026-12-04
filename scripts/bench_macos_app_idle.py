#!/usr/bin/env python3
"""Measure a packaged macOS candidate with an isolated synthetic ACP session.

The caller opens the candidate's new Chrome tab and starts a synthetic session.
No real Copilot data, credentials, or model requests are used. Chrome and the
fake agent are excluded from the deduplicated management-process footprint.
"""

import argparse
import ctypes
import hashlib
import json
import os
import platform
import shlex
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from bench_managed_idle import (
    footprint,
    host_property,
    local_executable,
    parent_pid,
    proc_path,
)
from bench_supervisor_idle import Timebase, read_usage

ROOT = Path(__file__).resolve().parent.parent


def run(app, node, seconds):
    if sys.platform != "darwin":
        raise RuntimeError("measurement requires macOS")
    app = local_executable(app)
    node = node.resolve(strict=True)
    if not node.is_file() or not os.access(node, os.X_OK):
        raise ValueError("synthetic Node executable unavailable")
    fake_agent = (ROOT / "test/fake-copilot.mjs").resolve(strict=True)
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

    with tempfile.TemporaryDirectory(
        prefix="acp-app-idle-", dir="/private/tmp"
    ) as temporary:
        root = Path(temporary)
        bin_dir = root / "bin"
        workspace = root / "workspace"
        bin_dir.mkdir(mode=0o700)
        workspace.mkdir(mode=0o700)
        wrapper = bin_dir / "copilot"
        wrapper.write_text(
            f'#!/bin/sh\nexec {shlex.quote(str(node))} {shlex.quote(str(fake_agent))} "$@"\n'
        )
        wrapper.chmod(0o700)
        agent_pid_file = root / "agent.pid"
        sessions = root / "sessions.json"
        data = root / "data"
        environment = {
            "PATH": os.pathsep.join(
                [str(bin_dir), str(node.parent), "/usr/bin", "/bin"]
            ),
            "TMPDIR": "/private/tmp",
            "FAKE_AGENT_PID_FILE": str(agent_pid_file),
            "FAKE_SESSION_FILE": str(sessions),
        }
        process = subprocess.Popen(
            [str(app), "--data-dir", str(data)],
            env=environment,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        print(
            json.dumps(
                {
                    "stage": "open_synthetic_session",
                    "workspace": str(workspace),
                    "app_pid": process.pid,
                }
            ),
            flush=True,
        )
        measured = None
        try:
            deadline = time.monotonic() + 120
            while time.monotonic() < deadline:
                if process.poll() is not None:
                    raise RuntimeError(
                        "packaged app exited before the synthetic session opened"
                    )
                try:
                    agent_text = agent_pid_file.read_text().strip()
                    saved_sessions = json.loads(sessions.read_text())
                    if agent_text.isdecimal() and len(saved_sessions) == 1:
                        agent = int(agent_text)
                        break
                except (OSError, ValueError, TypeError):
                    pass
                time.sleep(0.1)
            else:
                raise RuntimeError("synthetic session was not opened in time")

            supervisor = parent_pid(agent)
            guard = os.getpgid(agent)
            pids = {"app": process.pid, "supervisor": supervisor, "group_guard": guard}
            if (
                len(set([*pids.values(), agent])) != 4
                or parent_pid(supervisor) != process.pid
                or parent_pid(guard) != supervisor
                or os.getpgid(guard) != guard
                or proc_path(libc, process.pid) != app
                or proc_path(libc, supervisor) != app
                or proc_path(libc, guard) != app
                or proc_path(libc, agent) != node
            ):
                raise RuntimeError("synthetic process hierarchy was not confirmed")
            all_pids = {**pids, "synthetic_agent": agent}
            time.sleep(2)
            started = time.monotonic()
            initial = {key: read_usage(libc, pid) for key, pid in all_pids.items()}
            last = initial
            peaks = {key: value.phys_footprint for key, value in initial.items()}
            measurements = [footprint(pids)]
            print(
                json.dumps({"stage": "sampling", "duration_seconds": seconds}),
                flush=True,
            )
            while time.monotonic() - started < seconds:
                time.sleep(max(0, min(5, seconds - (time.monotonic() - started))))
                last = {key: read_usage(libc, pid) for key, pid in all_pids.items()}
                for key, value in last.items():
                    if value.proc_start_abstime != initial[key].proc_start_abstime:
                        raise RuntimeError("sampled process identity changed")
                    peaks[key] = max(peaks[key], value.phys_footprint)
                measurements.append(footprint(pids))
            elapsed = time.monotonic() - started
            if parent_pid(agent) != supervisor or parent_pid(guard) != supervisor:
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
            measured = {
                "scope": "packaged macOS app, supervisor and group guard with an idle synthetic ACP session",
                "os": platform.mac_ver()[0],
                "architecture": platform.machine(),
                "cpu": host_property("machdep.cpu.brand_string"),
                "memory_bytes": int(host_property("hw.memsize")),
                "app_sha256": hashlib.sha256(app.read_bytes()).hexdigest(),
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
                "limitations": "normal Chrome and fake Node agent excluded from management total; one synthetic session, one run; no real Copilot or model; not complete release acceptance",
            }
        finally:
            if process.poll() is None:
                process.send_signal(signal.SIGTERM)
                try:
                    process.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    process.kill()
                    process.wait(timeout=5)
                    raise RuntimeError("packaged app did not stop normally")
            if process.returncode != 0 or (data / "instance.lock").exists():
                raise RuntimeError("packaged app cleanup was not confirmed")
        return measured


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", required=True, type=Path)
    parser.add_argument("--node", required=True, type=Path)
    parser.add_argument("--seconds", type=int, default=60)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if not 60 <= args.seconds <= 300:
        parser.error("seconds must be between 60 and 300")
    result = run(args.app, args.node, args.seconds)
    with args.output.open("x", encoding="utf-8") as stream:
        json.dump(result, stream, ensure_ascii=False, indent=2)
        stream.write("\n")
    print(
        json.dumps(
            {
                "stage": "complete",
                "output": str(args.output),
                "management_peak_bytes": result[
                    "management_deduplicated_footprint_bytes"
                ]["sampled_peak"],
                "cpu_percent_one_core": result["cpu_percent_one_core"],
            }
        ),
        flush=True,
    )


if __name__ == "__main__":
    main()
