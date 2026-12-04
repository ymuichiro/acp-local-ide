import sys
import unittest
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
from bench_managed_idle import footprint, parse_footprint


class ManagedFootprintTests(unittest.TestCase):
    pids = {"server": 101, "supervisor": 102, "guard": 103}
    output = (
        "guard [103]: 64-bit    Footprint: 30 B (16384 bytes per page)\n"
        "server [101]: 64-bit    Footprint: 10 B (16384 bytes per page)\n"
        "supervisor [102]: 64-bit    Footprint: 20 B (16384 bytes per page)\n"
        "Summary Footprint: 50 B\n"
    )

    def test_uses_tool_summary_instead_of_adding_individual_values(self):
        result = parse_footprint(self.output, self.pids)
        self.assertEqual(result["deduplicated_bytes"], 50)
        self.assertEqual(
            result["individual_bytes"], {"server": 10, "supervisor": 20, "guard": 30}
        )
        with patch("bench_managed_idle.subprocess.run") as run:
            run.return_value.stdout = self.output
            self.assertEqual(footprint(self.pids), result)
            self.assertEqual(
                run.call_args.args[0][-6:], ["-p", "101", "-p", "102", "-p", "103"]
            )

    def test_rejects_missing_duplicate_extra_and_ambiguous_processes(self):
        for altered in [
            self.output.replace("supervisor [102]", "supervisor [104]"),
            self.output.replace("supervisor [102]", "supervisor [101]"),
            self.output + "extra [104]: 64-bit    Footprint: 4 B\n",
            self.output.replace("Summary Footprint: 50 B\n", ""),
            self.output + "Summary Footprint: 51 B\n",
        ]:
            with self.subTest(altered=altered), self.assertRaises(RuntimeError):
                parse_footprint(altered, self.pids)


if __name__ == "__main__":
    unittest.main()
