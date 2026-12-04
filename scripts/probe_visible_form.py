#!/usr/bin/env python3
"""Open a normal Chrome tab against a temporary synthetic ACP form fixture.

No external model, real workspace or credential is used. The one-time launch
code travels through pipes only and is not recorded in the output.
"""

import argparse
import json
import os
import queue
import re
import select
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path

from probe_safety import open_private_log


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--fixture", required=True, type=Path)
    parser.add_argument("--launcher", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    root = Path(__file__).resolve().parent.parent
    allowed = (root / "target" / "debug" / "deps").resolve()
    fixture = args.fixture.resolve(strict=True)
    launcher = args.launcher.resolve(strict=True)
    node = shutil.which("node")
    if (
        sys.platform != "darwin"
        or not node
        or not fixture.is_relative_to(allowed)
        or not launcher.is_relative_to(allowed)
        or not os.access(fixture, os.X_OK)
        or not os.access(launcher, os.X_OK)
    ):
        raise RuntimeError("local macOS fixture and launcher are required")
    records = []

    def record(event, success):
        records.append(
            {"sequence": len(records) + 1, "event": event, "success": bool(success)}
        )

    success = False
    with (
        open_private_log(args.output) as output,
        tempfile.TemporaryDirectory(prefix="acp-visible-form-") as temp,
    ):
        env = {
            "PATH": "/usr/bin:/bin",
            "HOME": temp,
            "TMPDIR": temp,
            "ACP_TEST_NODE": str(Path(node).resolve()),
            "ACP_TEST_BROWSER_EXISTING": "1",
        }
        process = subprocess.Popen(
            [
                str(fixture),
                "--ignored",
                "--exact",
                "elicitation_browser_fixture",
                "--nocapture",
            ],
            cwd=root,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
            bufsize=1,
            start_new_session=True,
        )
        stdin, stdout = process.stdin, process.stdout
        assert stdin is not None and stdout is not None  # Both streams use PIPE.
        lines: queue.Queue[str] = queue.Queue()
        threading.Thread(
            target=lambda: [lines.put(line) for line in stdout], daemon=True
        ).start()
        try:
            setup = None
            deadline = time.monotonic() + 30
            while time.monotonic() < deadline and process.poll() is None:
                try:
                    line = lines.get(timeout=0.2)
                except queue.Empty:
                    continue
                if "ACPBROWSER_FIXTURE=" in line:
                    setup = json.loads(line.split("ACPBROWSER_FIXTURE=", 1)[1])
                    break
            ready = (
                isinstance(setup, dict)
                and re.fullmatch(
                    r"127\.0\.0\.1:[1-9][0-9]{0,4}", setup.get("address", "")
                )
                and re.fullmatch(r"[a-f0-9]{64}", setup.get("code", ""))
            )
            record("synthetic_fixture_ready", ready)
            if ready:
                browser_env = {
                    "PATH": "/usr/bin:/bin",
                    "HOME": os.environ.get("HOME", temp),
                    "TMPDIR": temp,
                    "ACP_TEST_BROWSER_MODEL_PROBE": "1",
                }
                launched = subprocess.run(
                    [
                        str(launcher),
                        "--ignored",
                        "--exact",
                        "open_normal_browser_fixture",
                        "--nocapture",
                    ],
                    input=json.dumps(setup) + "\n",
                    text=True,
                    cwd=root,
                    env=browser_env,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=25,
                )
                record("normal_chrome_launcher", launched.returncode == 0)
                if launched.returncode == 0:
                    print(
                        "ACPBROWSER_LIVE_PORT=" + setup["address"].rsplit(":", 1)[1],
                        flush=True,
                    )
                    readable, _, _ = select.select([sys.stdin], [], [], 180)
                    success = (
                        bool(readable)
                        and sys.stdin.readline().strip() == "observed-success"
                    )
                    record("normal_chrome_operator_observation", success)
        finally:
            if process.poll() is None:
                try:
                    stdin.write("stop\n")
                    stdin.flush()
                    process.wait(timeout=15)
                except (OSError, subprocess.TimeoutExpired):
                    os.killpg(process.pid, signal.SIGTERM)
                    try:
                        process.wait(timeout=5)
                    except subprocess.TimeoutExpired:
                        os.killpg(process.pid, signal.SIGKILL)
                        process.wait(timeout=5)
            record("fixture_clean_exit", process.returncode == 0)
            stdin.close()
            stdout.close()
            for item in records:
                output.write(json.dumps(item) + "\n")
    return 0 if success and all(item["success"] for item in records) else 1


if __name__ == "__main__":
    raise SystemExit(main())
