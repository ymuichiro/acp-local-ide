import importlib.util
import plistlib
import signal
import subprocess
import unittest
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parent.parent
SPEC = importlib.util.spec_from_file_location(
    "disk_full", ROOT / "scripts/check_macos_disk_full.py"
)
if SPEC is None or SPEC.loader is None:
    raise ImportError("Could not load the test module")
disk_full = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(disk_full)


class DiskFullHarnessTests(unittest.TestCase):
    def setUp(self):
        self.image = Path("/private/tmp/own/test.sparseimage")
        self.mount = Path("/private/tmp/own/volume")

    def test_cleanup_detaches_only_the_exact_image(self):
        other = {
            "image-path": "/other/image",
            "system-entities": [
                {"dev-entry": "/dev/disk99", "mount-point": "/other/volume"}
            ],
        }
        own = {
            "image-path": str(self.image),
            "system-entities": [
                {"dev-entry": "/dev/disk10"},
                {"dev-entry": "/dev/disk11s1", "mount-point": str(self.mount)},
            ],
        }
        state = {"images": [other, own], "detached": []}

        def fake_command(args, **_kwargs):
            if args[1] == "info":
                return plistlib.dumps({"images": state["images"]})
            if args[1] == "detach":
                state["detached"].append(args[2])
                state["images"] = [other]
                return b""
            self.fail("unexpected operation")

        with (
            patch.object(disk_full, "command", side_effect=fake_command),
            patch.object(disk_full.os.path, "ismount", return_value=False),
        ):
            disk_full.detach_own_image(self.image, self.mount)
        self.assertEqual(state["detached"], [str(self.mount)])
        self.assertEqual(state["images"], [other])

    def test_cleanup_refuses_unexpected_mount_or_duplicate_image(self):
        own = {
            "image-path": str(self.image),
            "system-entities": [
                {"dev-entry": "/dev/disk10", "mount-point": "/unexpected"}
            ],
        }
        with (
            patch.object(disk_full, "attached_matches", return_value=[own]),
            patch.object(disk_full, "command") as command,
        ):
            with self.assertRaisesRegex(RuntimeError, "unexpected mount"):
                disk_full.detach_own_image(self.image, self.mount)
            command.assert_not_called()
        with (
            patch.object(disk_full, "attached_matches", return_value=[own, own]),
            patch.object(disk_full, "command") as command,
        ):
            with self.assertRaisesRegex(RuntimeError, "more than one"):
                disk_full.detach_own_image(self.image, self.mount)
            command.assert_not_called()

    def test_cleanup_does_not_remove_a_mount_with_no_matching_image(self):
        with (
            patch.object(disk_full, "attached_matches", return_value=[]),
            patch.object(disk_full.os.path, "ismount", return_value=True),
        ):
            with self.assertRaisesRegex(RuntimeError, "still attached"):
                disk_full.detach_own_image(self.image, self.mount)

    def test_timed_out_test_process_group_is_killed(self):
        class Process:
            pid = 12345
            calls = 0

            def communicate(self, timeout: float = 0) -> tuple[bytes, bytes]:
                self.calls += 1
                if self.calls == 1:
                    raise subprocess.TimeoutExpired("cargo", timeout)
                return b"", b""

        process = Process()
        with (
            patch.object(disk_full.subprocess, "Popen", return_value=process),
            patch.object(disk_full.os, "killpg") as kill,
        ):
            with self.assertRaises(subprocess.TimeoutExpired):
                disk_full.run_test({})
        kill.assert_called_once_with(12345, signal.SIGKILL)
        self.assertEqual(process.calls, 2)


if __name__ == "__main__":
    unittest.main()
