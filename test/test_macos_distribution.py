import importlib.util
import io
import json
import plistlib
import subprocess
import sys
import tempfile
import unittest
import uuid
import zipfile
from contextlib import redirect_stderr, redirect_stdout
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location(
    "macos_distribution", ROOT / "scripts/macos_distribution.py"
)
if spec is None or spec.loader is None:
    raise ImportError("Could not load the test module")
distribution = importlib.util.module_from_spec(spec)
spec.loader.exec_module(distribution)


def candidate(parent: Path, identifier: str = "com.ymuichiro.acplocalide") -> Path:
    app = parent / "acp-local-ide.app"
    macos = app / "Contents/MacOS"
    resources = app / "Contents/Resources"
    macos.mkdir(parents=True)
    resources.mkdir(parents=True)
    (macos / "acp-local-ide").write_bytes(b"synthetic executable")
    (app / "Contents/Info.plist").write_bytes(
        plistlib.dumps(
            {
                "CFBundleIdentifier": identifier,
                "CFBundlePackageType": "APPL",
                "CFBundleShortVersionString": "0.1.0",
                "CFBundleExecutable": "acp-local-ide",
            }
        )
    )
    for name in ("LICENSE", "LICENSE-LUCIDE", "THIRD-PARTY-CARGO.txt"):
        (resources / name).write_text(name, encoding="utf-8")
    return app


class DistributionTest(unittest.TestCase):
    def test_cargo_notice_uses_the_macos_configuration_and_retains_checked_text(self):
        notice = b"synthetic source-verified license inventory\n"

        def generate(command: list[str], *, cwd: Path) -> None:
            self.assertEqual(cwd, ROOT)
            self.assertEqual(
                command[:4],
                [
                    sys.executable,
                    str(ROOT / "scripts/check_license_sources.py"),
                    "--cargo-about",
                    "cargo-about",
                ],
            )
            self.assertEqual(
                command[4:7],
                [
                    "--config",
                    str(ROOT / "docs/licenses-macos.toml"),
                    "--output",
                ],
            )
            Path(command[7]).write_bytes(notice)

        with mock.patch.object(distribution, "run", side_effect=generate):
            self.assertEqual(distribution.complete_cargo_notice("cargo-about"), notice)

    def test_preview_is_rejected_before_signing(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            app = candidate(directory, "local.acp-local-ide.preview")
            output = directory / "output"
            with mock.patch.object(distribution, "run") as run:
                with self.assertRaisesRegex(ValueError, "preview"):
                    distribution.prepare(
                        app, "Developer ID Application: example", output, "cargo-about"
                    )
            run.assert_not_called()
            self.assertFalse(output.exists())

    def test_incomplete_notices_do_not_create_output(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            app = candidate(directory)
            output = directory / "output"
            with mock.patch.object(
                distribution, "check_notices", side_effect=ValueError("incomplete")
            ):
                with self.assertRaisesRegex(ValueError, "incomplete"):
                    distribution.prepare(
                        app, "Developer ID Application: example", output, "cargo-about"
                    )
            self.assertFalse(output.exists())

    def test_gatekeeper_keeps_success_output_private(self):
        origin = "origin=Developer ID Application: SYNTHETIC_SUBJECT"
        stdout = io.StringIO()
        stderr = io.StringIO()
        with (
            mock.patch.object(
                distribution.subprocess,
                "run",
                return_value=subprocess.CompletedProcess(
                    ["/usr/sbin/spctl"], 0, "source=Notarized Developer ID", origin
                ),
            ) as run,
            redirect_stdout(stdout),
            redirect_stderr(stderr),
        ):
            distribution.assess_gatekeeper(Path("candidate.app"))
        run.assert_called_once_with(
            [
                "/usr/sbin/spctl",
                "--assess",
                "--type",
                "execute",
                "--verbose=2",
                "candidate.app",
            ],
            check=True,
            text=True,
            capture_output=True,
            cwd=None,
        )
        self.assertEqual(stdout.getvalue() + stderr.getvalue(), "")

    def test_gatekeeper_failure_preserves_nonzero_exit_without_printing_diagnostics(
        self,
    ):
        origin = "origin=SYNTHETIC_SUBJECT (SYNTHETIC_TEAM)"
        command = ["/usr/sbin/spctl", "--assess", "candidate.app"]
        failure = subprocess.CalledProcessError(
            3, command, "SYNTHETIC_ARGUMENT", origin
        )
        stdout = io.StringIO()
        stderr = io.StringIO()
        with (
            mock.patch.object(distribution.subprocess, "run", side_effect=failure),
            mock.patch.object(
                distribution,
                "verify_distribution",
                side_effect=lambda *_: distribution.assess_gatekeeper(
                    Path("candidate.app")
                ),
            ),
            mock.patch.object(distribution.sys, "platform", "darwin"),
            mock.patch.object(
                sys,
                "argv",
                [
                    "macos_distribution.py",
                    "verify",
                    "--directory",
                    ".",
                    "--version",
                    "0.1.0",
                    "--team-id",
                    "SYNTHETIC_TEAM",
                ],
            ),
            redirect_stdout(stdout),
            redirect_stderr(stderr),
        ):
            self.assertEqual(distribution.main(), 1)
        self.assertEqual(stdout.getvalue(), "")
        self.assertEqual(
            stderr.getvalue(),
            "Distribution step did not complete: Gatekeeper assessment failed\n",
        )

    def test_signing_failure_does_not_print_fingerprint_from_tool_arguments(self):
        fingerprint = "a" * 40
        command = ["/usr/bin/codesign", "--sign", fingerprint, "candidate.app"]
        failure = subprocess.CalledProcessError(
            1, command, "SYNTHETIC_STDOUT", "SYNTHETIC_STDERR"
        )
        with mock.patch.object(distribution.subprocess, "run", side_effect=failure):
            with self.assertRaises(ValueError) as raised:
                distribution.run_private(command, "Developer ID signing failed")
        self.assertEqual(str(raised.exception), "Developer ID signing failed")
        self.assertTrue(raised.exception.__suppress_context__)

    def test_wrong_zip_hash_or_notary_warnings_block_the_final_zip(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            app = candidate(directory)
            identifier = str(uuid.uuid4())
            submission = directory / distribution.SUBMISSION
            submission.write_bytes(b"submitted zip")
            state = {
                **distribution.candidate_details(app),
                "app": app.name,
                "cdhash": "abc123",
                "submission_sha256": distribution.digest(submission),
            }
            (directory / distribution.STATE).write_text(
                json.dumps(state), encoding="utf-8"
            )
            commands = []

            def fake_run(command, **_kwargs):
                commands.append(command)
                output = (
                    {
                        "id": identifier,
                        "name": distribution.SUBMISSION,
                        "status": "Accepted",
                    }
                    if "info" in command
                    else {
                        "jobId": identifier,
                        "status": "Accepted",
                        "sha256": archive_hash,
                        "ticketContents": [{"cdhash": "abc123"}],
                        "issues": [{"severity": "warning"}],
                    }
                )
                return mock.Mock(stdout=json.dumps(output), stderr="")

            with (
                mock.patch.object(distribution, "signature", return_value="abc123"),
                mock.patch.object(distribution, "run", side_effect=fake_run),
            ):
                for archive_hash, error in (
                    ("different", "ZIP hash"),
                    (state["submission_sha256"], "notary log has issues"),
                ):
                    with self.subTest(error=error):
                        with self.assertRaisesRegex(ValueError, error):
                            distribution.finalize(
                                directory,
                                identifier,
                                "test-profile",
                                reject_notary_issues=True,
                            )
                        self.assertFalse(
                            any("stapler" in command for command in commands)
                        )
                        self.assertFalse((directory / distribution.FINAL).exists())

    def test_accepted_matching_log_produces_stapled_archive_and_checksum(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            app = candidate(directory)
            identifier = str(uuid.uuid4())
            submission = directory / distribution.SUBMISSION
            submission.write_bytes(b"submitted zip")
            state = {
                **distribution.candidate_details(app),
                "app": app.name,
                "cdhash": "abc123",
                "submission_sha256": distribution.digest(submission),
            }
            (directory / distribution.STATE).write_text(
                json.dumps(state), encoding="utf-8"
            )
            commands = []

            def fake_run(command, **_kwargs):
                commands.append(command)
                if "info" in command:
                    output = {
                        "id": identifier,
                        "name": distribution.SUBMISSION,
                        "status": "Accepted",
                    }
                elif "log" in command:
                    output = {
                        "jobId": identifier,
                        "status": "Accepted",
                        "sha256": state["submission_sha256"],
                        "ticketContents": [{"cdhash": "abc123"}],
                        "issues": None,
                    }
                else:
                    output = {}
                    if command[0] == "/usr/bin/ditto":
                        with zipfile.ZipFile(command[-1], "w") as archive:
                            archive.writestr(
                                f"{app.name}/Contents/MacOS/acp-local-ide",
                                b"synthetic executable",
                            )
                return mock.Mock(stdout=json.dumps(output), stderr="")

            with (
                mock.patch.object(distribution, "signature", return_value="abc123"),
                mock.patch.object(distribution, "run", side_effect=fake_run),
            ):
                distribution.finalize(
                    directory,
                    identifier,
                    "test-profile",
                    keychain=directory / "synthetic.keychain-db",
                    reject_notary_issues=True,
                )
            archive = directory / distribution.FINAL
            with zipfile.ZipFile(archive) as result:
                launcher = f"{app.name}/Contents/MacOS/acp-local-ide"
                self.assertIn(
                    f'launcher="$HOME"/Applications/{launcher}\n'.encode(),
                    result.read("README.txt"),
                )
                self.assertNotIn("検証用リリース".encode(), result.read("README.txt"))
                self.assertIn(launcher, result.namelist())
            for command in commands:
                if "notarytool" in command:
                    self.assertIn("--keychain", command)
                    self.assertIn(str(directory / "synthetic.keychain-db"), command)
            self.assertEqual(
                (directory / "SHA256SUMS.txt").read_text(),
                f"{distribution.digest(archive)}  {distribution.FINAL}\n",
            )
            self.assertEqual(
                json.loads((directory / "notary-log.json").read_text())["jobId"],
                identifier,
            )
            self.assertTrue(any("staple" in command for command in commands))
            self.assertTrue(any("validate" in command for command in commands))
            self.assertFalse(any("submit" in command for command in commands))


if __name__ == "__main__":
    unittest.main()
