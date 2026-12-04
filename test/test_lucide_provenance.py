import hashlib
import json
import os
import shutil
import stat
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT / "scripts"))
import build_macos_preview as bundle
import check_lucide_icons as icons
import package_macos_preview as package


@unittest.skipUnless(hasattr(os, "O_NOFOLLOW"), "checks require no-follow file support")
class LucideProvenanceTest(unittest.TestCase):
    def test_current_sprite_matches_each_pinned_icon(self):
        manifest, sources = icons.load_sources()
        page = (ROOT / "public" / "index.html").read_text(encoding="utf-8")
        start, end = icons.sprite_bounds(page)
        self.assertEqual(page[start:end], icons.sprite(manifest, sources))
        self.assertEqual(len(manifest["icons"]), 32)

    def test_source_or_license_change_is_rejected(self):
        for relative in ["LICENSE", "icons/plus.svg"]:
            with self.subTest(relative=relative), tempfile.TemporaryDirectory() as temp:
                vendor = Path(temp) / "lucide"
                shutil.copytree(icons.VENDOR, vendor)
                with (vendor / relative).open("ab") as target:
                    target.write(b"changed")
                with mock.patch.object(icons, "VENDOR", vendor):
                    with self.assertRaises(ValueError):
                        icons.load_sources()

    def test_active_svg_content_is_rejected_even_if_hash_is_changed(self):
        with tempfile.TemporaryDirectory() as temp:
            vendor = Path(temp) / "lucide"
            shutil.copytree(icons.VENDOR, vendor)
            path = vendor / "icons" / "plus.svg"
            altered = path.read_bytes().replace(b"<path ", b'<path onload="run()" ', 1)
            path.write_bytes(altered)
            manifest_path = vendor / "provenance.json"
            manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
            manifest["sha256"]["plus.svg"] = hashlib.sha256(altered).hexdigest()
            manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
            with mock.patch.object(icons, "VENDOR", vendor):
                checked_manifest, sources = icons.load_sources()
                with self.assertRaises(ValueError):
                    icons.sprite(checked_manifest, sources)

    def test_bundle_rejects_stale_binary_and_contains_checked_cargo_notices(self):
        manifest, sources = icons.load_sources()
        current_sprite = icons.sprite(manifest, sources).encode("utf-8")
        with tempfile.TemporaryDirectory() as temp:
            directory = Path(temp)
            stale = directory / "stale"
            stale.write_bytes(b"old preview binary")
            stale.chmod(0o700)
            with self.assertRaises(ValueError):
                bundle.build(stale, directory / "stale.app")
            self.assertFalse((directory / "stale.app").exists())

            binary = directory / "current"
            # The sprite straddles the streaming search's 1 MiB boundary.
            binary.write_bytes(b"x" * (1024 * 1024 - 20) + current_sprite + b"end")
            binary.chmod(0o700)
            result = directory / "Preview Tools.app"
            bundle.build(binary, result)
            resources = result / "Contents" / "Resources"
            self.assertEqual(
                (resources / "LICENSE").read_bytes(), (ROOT / "LICENSE").read_bytes()
            )
            self.assertEqual(
                (resources / "LICENSE-LUCIDE").read_bytes(), sources["LICENSE"]
            )
            self.assertEqual(
                (resources / "THIRD-PARTY-CARGO.txt").read_bytes(),
                bundle.checked_cargo_notice(),
            )
            self.assertTrue(
                stat.S_IMODE(
                    (result / "Contents" / "MacOS" / "acp-local-ide-preview-app")
                    .stat()
                    .st_mode
                )
                & 0o111
            )
            archive = directory / "preview.zip"
            package.package(result, archive)
            with zipfile.ZipFile(archive) as zipped:
                instructions = zipped.read("README.txt")
                launcher = "Preview Tools.app/Contents/MacOS/acp-local-ide-preview-app"
                self.assertIn(
                    f"""launcher="$HOME"/'Applications/{launcher}'\n""".encode(),
                    instructions,
                )
                self.assertIn(launcher, zipped.namelist())
                self.assertIn("開発プレビュー".encode(), instructions)
                self.assertEqual(
                    zipped.read(
                        "Preview Tools.app/Contents/Resources/THIRD-PARTY-CARGO.txt"
                    ),
                    bundle.checked_cargo_notice(),
                )
            with (resources / "THIRD-PARTY-CARGO.txt").open("ab") as modified:
                modified.write(b"changed")
            with self.assertRaisesRegex(
                ValueError, "does not match the checked inventory"
            ):
                package.package(result, directory / "altered-notice.zip")
            (resources / "THIRD-PARTY-CARGO.txt").unlink()
            with self.assertRaises(ValueError):
                package.package(result, directory / "missing-notice.zip")

    def test_bundle_rejects_notice_with_mismatched_dependency_fingerprint(self):
        with tempfile.TemporaryDirectory() as temp:
            notice = Path(temp) / "partial.txt"
            notice.write_bytes(
                bundle.checked_cargo_notice().replace(
                    b"Cargo.lock SHA-256:", b"Changed.lock SHA-256:"
                )
            )
            with mock.patch.object(bundle, "CARGO_NOTICE", notice):
                with self.assertRaisesRegex(ValueError, "does not match Cargo.lock"):
                    bundle.checked_cargo_notice()


if __name__ == "__main__":
    unittest.main()
