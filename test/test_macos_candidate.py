import importlib.util
import plistlib
import subprocess
import sys
import tempfile
import tomllib
import unittest
import zipfile
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
spec = importlib.util.spec_from_file_location(
    "macos_candidate", ROOT / "scripts/build_macos_candidate.py"
)
if spec is None or spec.loader is None:
    raise ImportError("Could not load the test module")
candidate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(candidate)
import package_macos_candidate as packaging
from macos_app_icon import ICON_FILES, ICON_INFO

VERSION = tomllib.loads((ROOT / "Cargo.toml").read_text(encoding="utf-8"))["package"][
    "version"
]


def fixture_binary(directory: Path) -> Path:
    binary = directory / "candidate-binary"
    binary.write_bytes(
        b"fixture\n"
        + b"\n".join(
            (ROOT / name).read_bytes()
            for name in (
                "public/index.html",
                "public/app.mjs",
                "public/style.css",
                "public/git-review.mjs",
                "public/vendor/notelligent-ui/notelligent-ui.css",
                "public/vendor/notelligent-ui/notelligent-ui.mjs",
            )
        )
    )
    binary.chmod(0o755)
    return binary


def candidate_cli(command, **_):
    if command[-1] == "--version":
        stdout = f"acp-local-ide candidate {VERSION} (acp-local-ide-app)\n"
    elif command[-1] == "--help":
        stdout = "Export session history as JSONL from the application.\n"
    else:
        raise AssertionError(f"Unexpected candidate command: {command[-1]}")
    return subprocess.CompletedProcess(command, 0, stdout, "")


def fixture_icon(resources: Path) -> dict[str, str]:
    for relative in ICON_FILES:
        (resources / Path(relative).name).write_bytes(b"icon fixture")
    return ICON_INFO.copy()


class CandidateTest(unittest.TestCase):
    def test_candidate_contains_current_ui_and_checked_notices(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            binary = fixture_binary(directory)
            output = directory / "candidate.app"
            with (
                mock.patch.object(
                    candidate,
                    "complete_cargo_notice",
                    return_value=b"checked inventory",
                ),
                mock.patch.object(
                    candidate.subprocess, "run", side_effect=candidate_cli
                ),
                mock.patch.object(
                    candidate, "compile_app_icon", side_effect=fixture_icon
                ),
            ):
                candidate.build(binary, output, "cargo-about")
            info = plistlib.loads((output / "Contents/Info.plist").read_bytes())
            self.assertEqual(info["CFBundleDisplayName"], "ACP Local IDE")
            self.assertEqual(info["CFBundleName"], "ACP Local IDE")
            self.assertEqual(info["CFBundleIdentifier"], "com.ymuichiro.acplocalide")
            self.assertEqual(info["CFBundleShortVersionString"], VERSION)
            self.assertEqual(info["CFBundleVersion"], VERSION)
            self.assertEqual(info["CFBundleExecutable"], "acp-local-ide-app")
            self.assertEqual(info["CFBundleIconName"], "AppIcon")
            self.assertEqual(info["CFBundleIconFile"], "AppIcon")
            self.assertEqual(
                (output / "Contents/Resources/THIRD-PARTY-CARGO.txt").read_bytes(),
                b"checked inventory",
            )
            self.assertEqual(
                (output / "Contents/MacOS/acp-local-ide-app").read_bytes(),
                binary.read_bytes(),
            )
            self.assertEqual(
                (output / "Contents/Resources/CANDIDATE-README.txt")
                .read_text(encoding="utf-8")
                .splitlines()[0],
                "ACP Local IDE 配布候補",
            )

    def test_incomplete_notice_does_not_create_candidate(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            output = directory / "candidate.app"
            with mock.patch.object(
                candidate,
                "complete_cargo_notice",
                side_effect=ValueError("incomplete notices"),
            ):
                with self.assertRaisesRegex(ValueError, "incomplete notices"):
                    candidate.build(fixture_binary(directory), output, "cargo-about")
            self.assertFalse(output.exists())

    def test_preview_binary_cannot_be_relabelled_as_candidate(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            output = directory / "candidate.app"
            result = subprocess.CompletedProcess(
                [], 0, f"acp-local-ide preview {VERSION}\n", ""
            )
            with (
                mock.patch.object(
                    candidate,
                    "complete_cargo_notice",
                    return_value=b"checked inventory",
                ),
                mock.patch.object(candidate.subprocess, "run", return_value=result),
            ):
                with self.assertRaisesRegex(ValueError, "candidate launcher"):
                    candidate.build(fixture_binary(directory), output, "cargo-about")
            self.assertFalse(output.exists())

    def test_candidate_archive_contains_only_expected_files_and_never_overwrites(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            binary = fixture_binary(directory)
            app = directory / "candidate.app"
            archive = directory / "candidate.zip"
            with (
                mock.patch.object(
                    candidate,
                    "complete_cargo_notice",
                    return_value=b"checked inventory",
                ),
                mock.patch.object(
                    candidate.subprocess, "run", side_effect=candidate_cli
                ),
                mock.patch.object(
                    candidate, "compile_app_icon", side_effect=fixture_icon
                ),
            ):
                candidate.build(binary, app, "cargo-about")
            with mock.patch.object(
                packaging, "check_notices", return_value=b"checked inventory"
            ):
                packaging.package(app, archive, "cargo-about")
                with zipfile.ZipFile(archive) as result:
                    self.assertEqual(
                        set(result.namelist()),
                        {f"candidate.app/{name}" for name in packaging.FILES}
                        | {"README.txt"},
                    )
                    instructions = result.read("README.txt")
                    launcher = "candidate.app/Contents/MacOS/acp-local-ide-app"
                    self.assertIn(
                        f'"$HOME"/Applications/{launcher} setup\n'.encode(),
                        instructions,
                    )
                    self.assertIn(launcher, result.namelist())
                    self.assertIn("未署名・未公証の検証用候補".encode(), instructions)
                    self.assertEqual(
                        result.read(
                            "candidate.app/Contents/Resources/THIRD-PARTY-CARGO.txt"
                        ),
                        b"checked inventory",
                    )
                    self.assertTrue(
                        (
                            result.getinfo(
                                "candidate.app/Contents/MacOS/acp-local-ide-app"
                            ).external_attr
                            >> 16
                        )
                        & 0o111
                    )
                original = archive.read_bytes()
                with self.assertRaises(FileExistsError):
                    packaging.package(app, archive, "cargo-about")
                self.assertEqual(archive.read_bytes(), original)
                (app / "private-data").write_text(
                    "must not be packaged", encoding="utf-8"
                )
                refused = directory / "refused.zip"
                with self.assertRaisesRegex(ValueError, "bundle contents"):
                    packaging.package(app, refused, "cargo-about")
                self.assertFalse(refused.exists())


if __name__ == "__main__":
    unittest.main()
