import ctypes
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
from probe_acp_group_stop import process_state


class SyntheticLibproc:
    def __init__(self, pid, status, result=16):
        self.pid, self.status, self.result = pid, status, result

    def proc_pidinfo(self, _pid, _flavor, _arg, buffer, _size):
        content = bytearray(16)
        content[4:8] = self.status.to_bytes(4, sys.byteorder)
        content[12:16] = self.pid.to_bytes(4, sys.byteorder)
        ctypes.memmove(buffer, bytes(content), len(content))
        return self.result


class GroupProbeStateTests(unittest.TestCase):
    def test_only_matching_group_and_valid_process_identity_can_be_classified(self):
        with patch("probe_acp_group_stop.os.getpgid", return_value=50):
            self.assertEqual(process_state(70, 50, SyntheticLibproc(70, 2)), "live")
            self.assertEqual(process_state(70, 50, SyntheticLibproc(70, 5)), "zombie")
            self.assertEqual(
                process_state(70, 50, SyntheticLibproc(71, 2)), "unavailable"
            )
            self.assertEqual(
                process_state(70, 50, SyntheticLibproc(70, 99)), "unavailable"
            )
            self.assertEqual(
                process_state(70, 50, SyntheticLibproc(70, 2, 0)), "unavailable"
            )
        with patch("probe_acp_group_stop.os.getpgid", return_value=51):
            self.assertEqual(
                process_state(70, 50, SyntheticLibproc(70, 2)), "other_group"
            )
        with patch("probe_acp_group_stop.os.getpgid", side_effect=ProcessLookupError):
            self.assertEqual(process_state(70, 50, SyntheticLibproc(70, 2)), "gone")
        with patch("probe_acp_group_stop.os.getpgid", side_effect=PermissionError):
            self.assertEqual(
                process_state(70, 50, SyntheticLibproc(70, 2)), "unavailable"
            )


if __name__ == "__main__":
    unittest.main()
