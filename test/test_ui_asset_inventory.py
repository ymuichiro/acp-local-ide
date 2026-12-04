import json
import os
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "inventory_ui_assets.py"


@unittest.skipUnless(
    hasattr(os, "O_NOFOLLOW"), "inventory requires no-follow file support"
)
class UiAssetInventoryTest(unittest.TestCase):
    def run_inventory(self, *args):
        return subprocess.run(
            [sys.executable, str(SCRIPT), *map(str, args)],
            capture_output=True,
            text=True,
            timeout=15,
        )

    def test_generated_inventory_detects_a_modified_record(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "inventory.json"
            self.assertEqual(self.run_inventory("--output", output).returncode, 0)
            self.assertEqual(self.run_inventory("--check", output).returncode, 0)
            report = json.loads(output.read_text(encoding="utf-8"))
            first_symbol = next(iter(report["inlineSymbolSha256"]))
            report["inlineSymbolSha256"][first_symbol] = "0" * 64
            output.write_text(json.dumps(report), encoding="utf-8")
            self.assertNotEqual(self.run_inventory("--check", output).returncode, 0)

    def test_existing_output_and_symlink_are_never_overwritten(self):
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "inventory.json"
            output.write_text("original", encoding="utf-8")
            self.assertNotEqual(self.run_inventory("--output", output).returncode, 0)
            link = Path(temporary) / "linked.json"
            link.symlink_to(output)
            self.assertNotEqual(self.run_inventory("--check", link).returncode, 0)
            self.assertEqual(output.read_text(encoding="utf-8"), "original")


if __name__ == "__main__":
    unittest.main()
