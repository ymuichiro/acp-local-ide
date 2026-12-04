#!/usr/bin/env python3
"""Observe group members immediately after an isolated macOS supervisor exits.

Only newly created, time-bounded synthetic processes are used. The supervisor
is the locally built preview's internal helper. No model, network, user files,
process IDs or paths are recorded in the output.
"""

import argparse
import ctypes
import json
import os
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from probe_safety import open_private_log

CHILD_COUNT = 4
MAX_SAMPLES = 20
GRANDCHILD = r"""
import os, signal, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
with open(sys.argv[1] + '.partial', 'x', encoding='ascii') as output:
    output.write(str(os.getpid()))
    output.flush()
os.rename(sys.argv[1] + '.partial', sys.argv[1])
time.sleep(8)
"""
AGENT = r"""
import os, signal, subprocess, sys, time
signal.signal(signal.SIGTERM, signal.SIG_IGN)
for index in range(int(sys.argv[2])):
    subprocess.Popen([sys.executable, '-u', '-c', sys.argv[3], os.path.join(sys.argv[1], str(index))],
                     stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                     close_fds=True)
time.sleep(10)
"""


def process_state(pid, group, libc):
    """Return a point-in-time classification; never signal an observed PID."""
    try:
        actual_group = os.getpgid(pid)
    except ProcessLookupError:
        return "gone"
    except OSError:
        return "unavailable"
    if actual_group != group:
        return "other_group"
    buf = ctypes.create_string_buffer(512)
    result = libc.proc_pidinfo(pid, 3, 0, buf, len(buf))  # PROC_PIDTBSDINFO
    if result < 16:
        try:
            os.getpgid(pid)
        except ProcessLookupError:
            return "gone"
        except OSError:
            pass
        return "unavailable"
    status = int.from_bytes(buf.raw[4:8], sys.byteorder)
    observed_pid = int.from_bytes(buf.raw[12:16], sys.byteorder)
    if observed_pid != pid:
        return "unavailable"
    if status == 5:  # SZOMB from macOS sys/proc.h
        return "zombie"
    return "live" if status in (1, 2, 3, 4) else "unavailable"


def one_sample(supervisor, root, libc):
    directory = root / f"case-{time.monotonic_ns()}"
    directory.mkdir()
    parent, child = socket.socketpair()
    parent.settimeout(5)
    env = {
        "PATH": "/usr/bin:/bin",
        "HOME": str(directory),
        "ACP_LOCAL_IDE_SUPERVISOR_FD": str(child.fileno()),
    }
    process = None
    try:
        process = subprocess.Popen(
            [
                str(supervisor),
                "--internal-acp-supervisor",
                sys.executable,
                "-u",
                "-c",
                AGENT,
                str(directory),
                str(CHILD_COUNT),
                GRANDCHILD,
            ],
            env=env,
            pass_fds=(child.fileno(),),
            stdin=subprocess.PIPE,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        child.close()
        reply = b""
        while len(reply) < 5:
            part = parent.recv(5 - len(reply))
            if not part:
                raise RuntimeError("supervisor handshake ended")
            reply += part
        agent_pid = int.from_bytes(reply[1:], "big")
        if reply[0] != 0 or agent_pid <= 1:
            raise RuntimeError("agent did not start")
        deadline = time.monotonic() + 5
        while not all(
            (directory / str(index)).is_file() for index in range(CHILD_COUNT)
        ):
            if time.monotonic() >= deadline or process.poll() is not None:
                raise RuntimeError("synthetic children did not become ready")
            time.sleep(0.01)
        pids = [
            int((directory / str(index)).read_text(encoding="ascii"))
            for index in range(CHILD_COUNT)
        ]
        group = os.getpgid(agent_pid)
        if (
            group <= 1
            or group == os.getpgrp()
            or group == process.pid
            or any(pid <= 1 or os.getpgid(pid) != group for pid in pids)
        ):
            raise RuntimeError("synthetic group identity was not established")
        parent.close()  # Simulates loss of the owner's private control endpoint.
        exit_status = process.wait(timeout=5)
        states = [process_state(pid, group, libc) for pid in pids]
        return {
            "supervisor_exit_success": exit_status == 0,
            "live": states.count("live"),
            "zombie": states.count("zombie"),
            "gone": states.count("gone"),
            "other_group": states.count("other_group"),
            "unavailable": states.count("unavailable"),
        }
    finally:
        parent.close()
        child.close()
        if process is not None:
            if process.poll() is None:
                process.kill()  # Only the helper created by this sample.
            try:
                process.wait(timeout=5)
            finally:
                if process.stdin:
                    process.stdin.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--supervisor-binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--samples", type=int, default=10)
    args = parser.parse_args()
    if sys.platform != "darwin" or not 1 <= args.samples <= MAX_SAMPLES:
        parser.error("macOS and a bounded sample count are required")
    root = Path(__file__).resolve().parent.parent
    supervisor = args.supervisor_binary.resolve(strict=True)
    if (
        not supervisor.is_relative_to((root / "target").resolve())
        or not supervisor.is_file()
        or not os.access(supervisor, os.X_OK)
    ):
        parser.error("a local preview supervisor is required")
    libc = ctypes.CDLL(None, use_errno=True)
    libc.proc_pidinfo.argtypes = [
        ctypes.c_int,
        ctypes.c_int,
        ctypes.c_uint64,
        ctypes.c_void_p,
        ctypes.c_int,
    ]
    libc.proc_pidinfo.restype = ctypes.c_int
    try:
        with open_private_log(args.output) as output:

            def record(**row):
                output.write(json.dumps(row, separators=(",", ":")) + "\n")
                output.flush()

            record(
                event="probe_start",
                samples=args.samples,
                children_per_sample=CHILD_COUNT,
                external_model_requests=0,
            )
            with tempfile.TemporaryDirectory(prefix="acp-group-stop-") as temporary:
                root = Path(temporary).resolve()
                for index in range(args.samples):
                    record(
                        event="sample",
                        index=index + 1,
                        **one_sample(supervisor, root, libc),
                    )
            record(event="probe_end", observation_complete=True)
    except (OSError, RuntimeError, ValueError, subprocess.SubprocessError) as error:
        # Do not print subprocess output, paths, identifiers or environment.
        print(f"Probe did not finish: {type(error).__name__}", file=sys.stderr)
        return 1
    print("Group-stop probe finished; structural metadata only.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
