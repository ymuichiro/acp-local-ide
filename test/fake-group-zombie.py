#!/usr/bin/env python3
"""Bounded test fixture: hold one exited child in the original ACP group.

The holder changes its process group and waits at most four seconds before
reaping that child. It writes only test markers inside a caller-supplied
temporary directory and never performs network or model operations.
"""

import os
import subprocess
import sys
import time
from pathlib import Path


def marker(path):
    partial = path.with_suffix(".partial")
    partial.write_text("ready", encoding="ascii")
    os.replace(partial, path)


def holder(group, ready, finished):
    child = subprocess.Popen(
        [sys.executable, "-c", "pass"],
        process_group=group,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    try:
        deadline = time.monotonic() + 3
        waitid = getattr(os, "waitid", None)
        if not callable(waitid):
            raise RuntimeError("waitid is required for the zombie fixture")
        while waitid(os.P_PID, child.pid, os.WEXITED | os.WNOHANG | os.WNOWAIT) is None:
            if time.monotonic() >= deadline:
                raise RuntimeError("synthetic child did not exit")
            time.sleep(0.01)
        marker(ready)
        time.sleep(4)
    finally:
        child.wait(timeout=3)
        marker(finished)


def agent(ready, finished):
    group = os.getpgrp()
    if group <= 1:
        raise RuntimeError("invalid synthetic group")
    subprocess.Popen(
        [
            sys.executable,
            "-u",
            __file__,
            "holder",
            str(group),
            str(ready),
            str(finished),
        ],
        process_group=0,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    sys.stdin.read()


def relay(ready, finished, fake_agent, arguments):
    if "--acp" in arguments:
        group = os.getpgrp()
        if group <= 1:
            raise RuntimeError("invalid synthetic group")
        subprocess.Popen(
            [
                sys.executable,
                "-u",
                __file__,
                "holder",
                str(group),
                str(ready),
                str(finished),
            ],
            process_group=0,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
    # The same PID and group become the synthetic ACP agent. No shell is used.
    os.execvp("node", ["node", fake_agent, *arguments])


if __name__ == "__main__":
    if len(sys.argv) == 4 and sys.argv[1] == "agent":
        agent(Path(sys.argv[2]), Path(sys.argv[3]))
    elif len(sys.argv) == 5 and sys.argv[1] == "holder":
        holder(int(sys.argv[2]), Path(sys.argv[3]), Path(sys.argv[4]))
    elif len(sys.argv) >= 5 and sys.argv[1] == "relay":
        relay(Path(sys.argv[2]), Path(sys.argv[3]), sys.argv[4], sys.argv[5:])
    else:
        raise SystemExit(2)
