"""The SQLite source check must reject changed and ambiguous inputs."""

import hashlib
import io
import sys
import tarfile
import tempfile
import unittest
import zipfile
from contextlib import redirect_stdout
from pathlib import Path
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
import check_sqlite_provenance as audit


def fixture(crate_change=None, duplicate=False):
    content = {name: f"synthetic {name}".encode() for name in audit.NAMES}
    official = io.BytesIO()
    with zipfile.ZipFile(official, "w") as result:
        for name, data in content.items():
            result.writestr(f"sqlite-amalgamation-3540100/{name}", data)
    crate = io.BytesIO()
    with tarfile.open(fileobj=crate, mode="w:gz") as result:
        for name, data in content.items():
            if name == crate_change:
                data += b" modified"
            info = tarfile.TarInfo(
                f"libsqlite3-sys-{audit.CRATE_VERSION}/sqlite3/{name}"
            )
            info.size = len(data)
            result.addfile(info, io.BytesIO(data))
            if duplicate and name == "sqlite3.c":
                result.addfile(info, io.BytesIO(data))
    return crate.getvalue(), official.getvalue()


class SQLiteProvenanceTest(unittest.TestCase):
    def run_check(
        self, crate, official, lock_checksum=None, official_hash=None, bad_local=False
    ):
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            archive = root / "source.crate"
            archive.write_bytes(crate)
            checksum = lock_checksum or hashlib.sha256(crate).hexdigest()
            lock = root / "Cargo.lock"
            lock.write_text(
                f'''[[package]]\nname = "libsqlite3-sys"\nversion = "{audit.CRATE_VERSION}"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "{checksum}"\n'''
            )
            source_dir = root / "source"
            source_dir.mkdir()
            for name in audit.NAMES:
                content = f"synthetic {name}".encode()
                (source_dir / name).write_bytes(
                    content
                    + (b" modified" if bad_local and name == "sqlite3.h" else b"")
                )
            expected = official_hash or hashlib.sha3_256(official).hexdigest()
            with patch.object(audit, "OFFICIAL_SHA3", expected):
                return audit.check(archive, official, lock, source_dir)

    def test_matching_sources_are_identified(self):
        crate, official = fixture()
        report = self.run_check(crate, official)
        self.assertTrue(report["all_sources_match"])
        self.assertTrue(report["registry_source_matches"])
        self.assertEqual(set(report["source_sha256"]), set(audit.NAMES))

    def test_changed_sqlite_source_is_rejected(self):
        crate, official = fixture(crate_change="sqlite3.c")
        with self.assertRaisesRegex(ValueError, "differs"):
            self.run_check(crate, official)

    def test_duplicate_archive_entry_is_rejected(self):
        crate, official = fixture(duplicate=True)
        with self.assertRaisesRegex(ValueError, "invalid SQLite crate entry"):
            self.run_check(crate, official)

    def test_crate_must_match_lock_checksum(self):
        crate, official = fixture()
        with self.assertRaisesRegex(ValueError, "Cargo.lock"):
            self.run_check(crate, official, lock_checksum="0" * 64)

    def test_official_archive_must_match_the_pinned_release(self):
        crate, official = fixture()
        with self.assertRaisesRegex(ValueError, "official archive hash"):
            self.run_check(crate, official, official_hash="0" * 64)

    def test_modified_unpacked_source_is_rejected(self):
        crate, official = fixture()
        with self.assertRaisesRegex(ValueError, "local SQLite source"):
            self.run_check(crate, official, bad_local=True)

    def test_existing_report_is_never_overwritten(self):
        crate, official = fixture()
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            crate_path = root / "source.crate"
            zip_path = root / "official.zip"
            lock = root / "Cargo.lock"
            output = root / "report.json"
            crate_path.write_bytes(crate)
            zip_path.write_bytes(official)
            lock.write_text(
                f'''[[package]]\nname = "libsqlite3-sys"\nversion = "{audit.CRATE_VERSION}"\nsource = "registry+https://github.com/rust-lang/crates.io-index"\nchecksum = "{hashlib.sha256(crate).hexdigest()}"\n'''
            )
            output.write_text("keep existing report")
            arguments = [
                "check",
                "--crate",
                str(crate_path),
                "--official-zip",
                str(zip_path),
                "--lock",
                str(lock),
                "--output",
                str(output),
            ]
            with (
                patch.object(
                    audit, "OFFICIAL_SHA3", hashlib.sha3_256(official).hexdigest()
                ),
                patch.object(sys, "argv", arguments),
                redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(audit.main(), 1)
            self.assertEqual(output.read_text(), "keep existing report")


if __name__ == "__main__":
    unittest.main()
