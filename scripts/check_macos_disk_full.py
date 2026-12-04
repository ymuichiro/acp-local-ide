#!/usr/bin/env python3
"""Run the ignored ENOSPC test on a disposable, size-limited APFS image.

Only the image made in a fresh private /private/tmp directory is attached or
detached. An unverified or still-attached image is retained for inspection.
"""

import argparse
import json
import os
import plistlib
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
from datetime import UTC, datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
HDIUTIL = "/usr/bin/hdiutil"
TEST = "store::tests::filesystem_enospc_preserves_data_and_recovers"


def command(args, *, timeout=90, env=None):
    result = subprocess.run(
        args, cwd=ROOT, env=env, capture_output=True, timeout=timeout
    )
    if result.returncode:
        error = (result.stderr + result.stdout).decode("utf-8", "replace")[-4000:]
        raise RuntimeError(
            f"{Path(args[0]).name} failed ({result.returncode}): {error}"
        )
    return result.stdout


def run_test(env):
    args = ["cargo", "test", "--lib", TEST, "--", "--ignored", "--exact", "--nocapture"]
    process = subprocess.Popen(
        args,
        cwd=ROOT,
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        start_new_session=True,
    )
    try:
        stdout, stderr = process.communicate(timeout=240)
    except BaseException:
        # The test belongs to a new process group, so a cancelled cargo process
        # cannot continue filling the image after cleanup begins.
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.communicate()
        raise
    if process.returncode:
        raise RuntimeError((stderr + stdout).decode("utf-8", "replace")[-4000:])
    return stdout


def attached_matches(image):
    info = plistlib.loads(command([HDIUTIL, "info", "-plist"]))
    if not isinstance(info.get("images"), list):
        raise RuntimeError("cannot inspect attached images")
    return [item for item in info["images"] if item.get("image-path") == str(image)]


def detach_own_image(image, mount):
    matches = attached_matches(image)
    if len(matches) > 1:
        raise RuntimeError("more than one attached image has the test path")
    if matches:
        entries = matches[0].get("system-entities", [])
        mounts = [item["mount-point"] for item in entries if item.get("mount-point")]
        if any(value != str(mount) for value in mounts):
            raise RuntimeError("test image has an unexpected mount point")
        devices = [item.get("dev-entry", "") for item in entries]
        device = next(
            (value for value in devices if re.fullmatch(r"/dev/disk[0-9]+", value)),
            None,
        )
        target = str(mount) if mounts else device
        if not target:
            raise RuntimeError("cannot determine the test image device")
        command([HDIUTIL, "detach", target])
    if attached_matches(image) or os.path.ismount(mount):
        raise RuntimeError("test image is still attached")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, help="create a new metadata-only JSON report"
    )
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("this test requires macOS")
    if args.output and args.output.exists():
        parser.error("output already exists")
    root = Path(tempfile.mkdtemp(prefix="acp-enospc-", dir="/private/tmp")).resolve()
    mount = root / "volume"
    mount.mkdir(mode=0o700)
    image = root / "test.sparseimage"
    nonce = secrets.token_hex(32)
    failure = None
    output = ""
    total = None
    try:
        command(
            [
                HDIUTIL,
                "create",
                "-size",
                "128m",
                "-fs",
                "APFS",
                "-type",
                "SPARSE",
                "-volname",
                "acp-enospc-test",
                str(image),
            ]
        )
        result = plistlib.loads(
            command(
                [
                    HDIUTIL,
                    "attach",
                    str(image),
                    "-mountpoint",
                    str(mount),
                    "-noautoopen",
                    "-nobrowse",
                    "-plist",
                ]
            )
        )
        mounts = [
            entry.get("mount-point")
            for entry in result.get("system-entities", [])
            if entry.get("mount-point")
        ]
        if mounts != [str(mount)] or len(attached_matches(image)) != 1:
            raise RuntimeError("test image did not mount at its requested location")
        total = shutil.disk_usage(mount).total
        if not 16 * 1024 * 1024 <= total <= 256 * 1024 * 1024:
            raise RuntimeError("test filesystem has an unsafe size")
        marker = mount / "acp-local-ide-full-test-marker"
        flags = os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW
        with os.fdopen(os.open(marker, flags, 0o600), "w", encoding="ascii") as handle:
            handle.write(nonce)
        env = dict(
            os.environ,
            ACP_TEST_FULL_VOLUME=str(mount),
            ACP_TEST_FULL_VOLUME_NONCE=nonce,
        )
        raw = run_test(env)
        output = raw.decode("utf-8", "replace")
        if not all(
            f"{mode}: filesystem ENOSPC" in output for mode in ("DELETE", "WAL")
        ):
            raise RuntimeError("test did not report both journal modes")
        if output.count("indexed image restoration rejected") != 2:
            raise RuntimeError(
                "test did not report both indexed image restoration failures"
            )
        if output.count("legacy image restoration rejected") != 2:
            raise RuntimeError(
                "test did not report both legacy image restoration failures"
            )
        if "RESTORE: insufficient APFS space" not in output:
            raise RuntimeError("test did not report restore recovery")
        if "BACKUP: insufficient APFS space" not in output:
            raise RuntimeError("test did not report backup recovery")
    except (subprocess.TimeoutExpired, KeyboardInterrupt) as error:
        print(
            f"Test image retained at {root}: interrupted operation could not be confirmed: {error}",
            file=sys.stderr,
        )
        return 1
    except Exception as error:
        failure = str(error)
    try:
        detach_own_image(image, mount)
    except Exception as error:
        print(
            f"Test image retained at {root}: cleanup could not be verified: {error}",
            file=sys.stderr,
        )
        return 1
    shutil.rmtree(root)
    report = {
        "measured_at_utc": datetime.now(UTC).isoformat(),
        "scope": "disposable 128 MiB APFS image; synthetic data; not physical disk exhaustion or power loss",
        "filesystem_total_bytes": total,
        "result": "FAIL" if failure else "PASS",
        "journal_modes": ["DELETE", "WAL"] if not failure else [],
        "restore_recovery": not failure,
        "legacy_image_recovery": not failure,
        "backup_recovery": not failure,
        "test_output": output.strip().splitlines(),
        "failure": failure,
        "cleanup": "image detached and temporary directory removed",
    }
    if args.output:
        with args.output.open("x", encoding="utf-8") as handle:
            json.dump(report, handle, ensure_ascii=False, indent=2)
            handle.write("\n")
    print(json.dumps(report, ensure_ascii=False, indent=2))
    return 1 if failure else 0


if __name__ == "__main__":
    raise SystemExit(main())
