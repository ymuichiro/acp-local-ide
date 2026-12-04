#!/usr/bin/env python3
"""Measure only the isolated development server, not browser-ready startup.

The agent is never started; --no-browser prevents browser access. A fresh,
temporary development store is reused across one warm-up and measured runs.
This does not satisfy the release performance criteria in IMPLEMENTATION_PLAN.
"""

import argparse
import datetime
import hashlib
import json
import math
import pathlib
import platform
import selectors
import signal
import statistics
import subprocess
import tempfile
import time


def query(*args):
    try:
        return subprocess.check_output(
            args, text=True, stderr=subprocess.DEVNULL
        ).strip()
    except (OSError, subprocess.CalledProcessError):
        return None


def run_once(binary, data, existing_ui):
    start = time.perf_counter()
    process = subprocess.Popen(
        [str(binary), "--experimental", "--data-dir", str(data), "--no-browser"]
        + (["--existing-ui"] if existing_ui else ["--development-ui"]),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    stdout, stderr = process.stdout, process.stderr
    assert stdout is not None and stderr is not None  # Both streams use PIPE.
    try:
        with selectors.DefaultSelector() as selector:
            selector.register(stdout, selectors.EVENT_READ)
            if not selector.select(15):
                raise RuntimeError("server did not report readiness within 15 seconds")
            line = stdout.readline()
        elapsed_ms = (time.perf_counter() - start) * 1000
        if not line.startswith("Development preview is running on 127.0.0.1:"):
            raise RuntimeError(f"unexpected readiness line: {line!r}")
        # Sample after a brief settling interval; this is not a long idle test.
        time.sleep(0.1)
        rss_text = query("ps", "-o", "rss=", "-p", str(process.pid))
        if rss_text is None:
            raise RuntimeError("could not read resident memory")
        rss_kib = int(rss_text)
        process.send_signal(signal.SIGINT)
        if process.wait(timeout=10) != 0:
            raise RuntimeError("server did not exit cleanly")
        if (data / "instance.lock").exists():
            raise RuntimeError("server left its lock behind")
        return {"ready_ms": round(elapsed_ms, 3), "rss_kib": rss_kib}
    finally:
        if process.poll() is None:
            process.kill()
            process.wait(timeout=10)
        stdout.close()
        stderr.close()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=pathlib.Path)
    parser.add_argument("--iterations", type=int, default=20)
    parser.add_argument("--output", type=pathlib.Path)
    parser.add_argument(
        "--existing-ui",
        action="store_true",
        help="serve the existing-interface preview",
    )
    args = parser.parse_args()
    if not 20 <= args.iterations <= 100:
        parser.error("iterations must be between 20 and 100")
    binary = args.binary.resolve(strict=True)
    digest = hashlib.sha256(binary.read_bytes()).hexdigest()
    with tempfile.TemporaryDirectory(prefix="acp-ide-start-bench-") as temp:
        data = pathlib.Path(temp).resolve() / "data"
        warmup = run_once(binary, data, args.existing_ui)
        samples = [
            run_once(binary, data, args.existing_ui) for _ in range(args.iterations)
        ]
    timings = sorted(sample["ready_ms"] for sample in samples)
    memory = [sample["rss_kib"] for sample in samples]
    result = {
        "measured_at_utc": datetime.datetime.now(datetime.UTC).isoformat(),
        "scope": "experimental server readiness only; no Chrome, UI, or agent; not release acceptance",
        "conditions": "release binary, one warm-up, reused empty SQLite store, loopback ephemeral port",
        "ui_mode": "existing-interface preview"
        if args.existing_ui
        else "development preview",
        "os": platform.platform(),
        "architecture": platform.machine(),
        "cpu": query("sysctl", "-n", "machdep.cpu.brand_string"),
        "memory_bytes": query("sysctl", "-n", "hw.memsize"),
        "binary_sha256": digest,
        "binary_bytes": binary.stat().st_size,
        "warmup": warmup,
        "iterations": args.iterations,
        "p50_ready_ms": round(statistics.median(timings), 3),
        "p95_ready_ms": timings[math.ceil(0.95 * len(timings)) - 1],
        "max_ready_ms": max(timings),
        "median_rss_kib": statistics.median(memory),
        "max_rss_kib": max(memory),
        "samples": samples,
    }
    encoded = json.dumps(result, ensure_ascii=False, indent=2) + "\n"
    if args.output:
        # Refuse to overwrite existing evidence.
        with args.output.open("x", encoding="utf-8") as stream:
            stream.write(encoded)
    print(encoded, end="")


if __name__ == "__main__":
    main()
