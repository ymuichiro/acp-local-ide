import hashlib
import struct
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import package_windows_candidate as packaging
import package_windows_preview as preview_packaging


def pe_with_ui(
    path: Path, marker: bytes = b"acp-local-ide-windows-app --choose-agent"
) -> None:
    header = bytearray(128)
    header[:2] = b"MZ"
    struct.pack_into("<I", header, 60, 64)
    header[64:68] = b"PE\0\0"
    struct.pack_into("<H", header, 68, 0x8664)
    struct.pack_into("<H", header, 88, 0x20B)
    path.write_bytes(
        bytes(header)
        + marker
        + b"".join(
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


def synthetic_inventory(directory: Path) -> Path:
    inventory = directory / "synthetic-notice.txt"
    lines = ["Synthetic packaging test fixture"]
    for label, name in (
        ("Cargo.lock", "Cargo.lock"),
        ("Cargo.toml", "Cargo.toml"),
        ("Config", "docs/licenses-windows-gnu.toml"),
    ):
        checksum = hashlib.sha256((ROOT / name).read_bytes()).hexdigest()
        lines.append(f"{label} SHA-256: {checksum}")
    inventory.write_text("\n".join(lines) + "\n", encoding="utf-8")
    return inventory


class WindowsCandidateTest(unittest.TestCase):
    def test_candidate_zip_has_only_expected_files_and_does_not_overwrite(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            binary, output = directory / "candidate.exe", directory / "candidate.zip"
            gcc, mingw = directory / "gcc-license", directory / "mingw-license"
            gcc.write_text("gcc notice", encoding="utf-8")
            mingw.write_text("mingw notice", encoding="utf-8")
            pe_with_ui(binary)
            inventory = synthetic_inventory(directory)
            packaging.package(binary, inventory, gcc, mingw, output)
            with zipfile.ZipFile(output) as archive:
                prefix = "acp-local-ide-windows-candidate/"
                expected = {
                    "acp-local-ide-windows-app.exe",
                    "choose-copilot-cli.cmd",
                    "CANDIDATE-README.txt",
                    "LICENSE",
                    "LICENSE-LUCIDE",
                    "THIRD-PARTY-CARGO.txt",
                    "THIRD-PARTY-GCC-MINGW.txt",
                    "THIRD-PARTY-MINGW-W64.txt",
                }
                self.assertEqual(
                    set(archive.namelist()), {prefix + name for name in expected}
                )
                self.assertEqual(
                    archive.read(prefix + "acp-local-ide-windows-app.exe"),
                    binary.read_bytes(),
                )
                self.assertEqual(
                    archive.read(prefix + "THIRD-PARTY-GCC-MINGW.txt"), b"gcc notice"
                )
                self.assertEqual(
                    archive.read(prefix + "THIRD-PARTY-MINGW-W64.txt"), b"mingw notice"
                )
                readme = archive.read(prefix + "CANDIDATE-README.txt").decode("utf-8")
                self.assertEqual(
                    readme.splitlines()[0], "ACP Local IDE Windows 配布候補"
                )
                helper = archive.read(prefix + "choose-copilot-cli.cmd")
                self.assertIn(b"Could not start ACP Local IDE.", helper)
                self.assertIn(
                    b'"%~dp0acp-local-ide-windows-app.exe" --choose-agent\r\n', helper
                )
            original = output.read_bytes()
            with self.assertRaises(FileExistsError):
                packaging.package(binary, inventory, gcc, mingw, output)
            self.assertEqual(output.read_bytes(), original)

    def test_preview_or_stale_ui_is_rejected(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            binary, output = directory / "preview.exe", directory / "candidate.zip"
            license_path = directory / "license"
            license_path.write_text("license", encoding="utf-8")
            inventory = synthetic_inventory(directory)
            pe_with_ui(binary, marker=b"acp-local-ide-windows-preview")
            with self.assertRaisesRegex(ValueError, "candidate launcher"):
                packaging.package(binary, inventory, license_path, license_path, output)
            self.assertFalse(output.exists())
            pe_with_ui(binary, marker=b"acp-local-ide-windows-app")
            with self.assertRaisesRegex(ValueError, "CLI selection"):
                packaging.package(binary, inventory, license_path, license_path, output)
            self.assertFalse(output.exists())
            pe_with_ui(binary)
            data = binary.read_bytes().replace(
                (ROOT / "public/style.css").read_bytes(), b"stale style"
            )
            binary.write_bytes(data)
            with self.assertRaisesRegex(ValueError, "current public/style.css"):
                packaging.package(binary, inventory, license_path, license_path, output)
            self.assertFalse(output.exists())

    def test_packagers_reject_a_notice_for_a_different_lockfile(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            binary, output = directory / "launcher.exe", directory / "launcher.zip"
            inventory = synthetic_inventory(directory)
            current = hashlib.sha256((ROOT / "Cargo.lock").read_bytes()).hexdigest()
            inventory.write_text(
                inventory.read_text(encoding="utf-8").replace(current, "0" * 64),
                encoding="utf-8",
            )
            license_path = directory / "license"
            license_path.write_text("notice", encoding="utf-8")
            for packager, launcher in (
                (packaging, b"acp-local-ide-windows-app --choose-agent"),
                (preview_packaging, b"acp-local-ide-windows-preview --choose-agent"),
            ):
                with self.subTest(launcher=launcher):
                    pe_with_ui(binary, marker=launcher)
                    with self.assertRaisesRegex(
                        ValueError, r"does not match Cargo\.lock"
                    ):
                        packager.package(
                            binary, inventory, license_path, license_path, output
                        )
                    self.assertFalse(output.exists())

    def test_preview_helper_targets_the_preview_executable(self):
        with tempfile.TemporaryDirectory() as root:
            directory = Path(root)
            binary, output = directory / "preview.exe", directory / "preview.zip"
            license_path = directory / "license"
            license_path.write_text("license", encoding="utf-8")
            pe_with_ui(binary, marker=b"acp-local-ide-windows-preview --choose-agent")
            inventory = synthetic_inventory(directory)
            preview_packaging.package(
                binary, inventory, license_path, license_path, output
            )
            with zipfile.ZipFile(output) as archive:
                prefix = "acp-local-ide-windows-preview/"
                readme = archive.read(prefix + "PREVIEW-README.txt").decode("utf-8")
                self.assertEqual(
                    readme.splitlines()[0], "ACP Local IDE Windows 開発プレビュー"
                )
                helper = archive.read(prefix + "choose-copilot-cli.cmd")
                self.assertIn(b"Could not start ACP Local IDE.", helper)
                self.assertIn(
                    b'"%~dp0acp-local-ide-windows-preview.exe" --choose-agent\r\n',
                    helper,
                )


if __name__ == "__main__":
    unittest.main()
