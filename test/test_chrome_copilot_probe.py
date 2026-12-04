import subprocess
import sys
import tempfile
import unittest
from pathlib import Path


class ChromeCopilotProbeSafetyTests(unittest.TestCase):
    def test_live_model_cannot_enable_synthetic_ancestor_access(self):
        root = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "must-not-exist.jsonl"
            result = subprocess.run(
                [
                    sys.executable,
                    str(root / "scripts/probe_chrome_copilot_model.py"),
                    "--test-binary",
                    "unused",
                    "--supervisor-binary",
                    "unused",
                    "--output",
                    str(output),
                    "--run-model",
                    "--synthetic-allow-workspace-ancestors",
                ],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=10,
                check=False,
            )
            self.assertEqual(result.returncode, 2)
            self.assertIn("only allowed with --synthetic", result.stderr)
            self.assertFalse(output.exists())

    def test_synthetic_tool_never_combines_with_live_model_or_unobserved_browser(self):
        root = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "must-not-exist.jsonl"
            base = [
                sys.executable,
                str(root / "scripts/probe_chrome_copilot_model.py"),
                "--test-binary",
                "unused",
                "--supervisor-binary",
                "unused",
                "--output",
                str(output),
            ]
            for extra in (
                ["--run-model", "--synthetic-tool", "allow", "--visible"],
                ["--synthetic-tool", "allow"],
                ["--run-model", "--headless-existing-ui"],
                ["--synthetic", "--headless-existing-ui", "--visible"],
            ):
                result = subprocess.run(
                    base + extra,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.PIPE,
                    stderr=subprocess.PIPE,
                    text=True,
                    timeout=10,
                    check=False,
                )
                self.assertEqual(result.returncode, 2)
                self.assertFalse(output.exists())

    def test_session_info_and_reference_checks_require_visible_synthetic_fixture(self):
        root = Path(__file__).resolve().parents[1]
        with tempfile.TemporaryDirectory() as temporary:
            output = Path(temporary) / "must-not-exist.jsonl"
            base = [
                sys.executable,
                str(root / "scripts/probe_chrome_copilot_model.py"),
                "--test-binary",
                "unused",
                "--supervisor-binary",
                "unused",
                "--output",
                str(output),
            ]
            for mode in ("--synthetic-reference", "--synthetic-session-info"):
                for extra in (
                    [mode],
                    [mode, "--visible", "--ui-start"],
                    [mode, "--visible", "--run-model"],
                ):
                    result = subprocess.run(
                        base + extra,
                        stdin=subprocess.DEVNULL,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        text=True,
                        timeout=10,
                        check=False,
                    )
                    self.assertEqual(result.returncode, 2)
                    self.assertFalse(output.exists())
            result = subprocess.run(
                base + ["--synthetic", "--visible", "--reference-only"],
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=10,
                check=False,
            )
            self.assertEqual(result.returncode, 2)
            self.assertFalse(output.exists())


if __name__ == "__main__":
    unittest.main()
