#!/usr/bin/env python3
"""Compare the pinned SQLite crate's source with SQLite's official archive.

No files are extracted. This is a source-identity check, not a legal opinion
or a complete audit of other dependencies and build assets.
"""

import argparse
import hashlib
import io
import json
import stat
import tarfile
import tomllib
import urllib.request
import zipfile
from pathlib import Path

SQLITE_VERSION = "3.54.1"
CRATE_VERSION = "0.39.1"
OFFICIAL_URL = "https://sqlite.org/2026/sqlite-amalgamation-3540100.zip"
OFFICIAL_SHA3 = "92281c86e2957f9b9305890f9ac04204caa7b677cc868dc326d942689df28e30"
NAMES = ("sqlite3.c", "sqlite3.h", "sqlite3ext.h")
MAX_ARCHIVE = 12 * 1024 * 1024
MAX_FILE = 12 * 1024 * 1024


def bounded_file(path, limit):
    with path.open("rb") as source:
        data = source.read(limit + 1)
    if len(data) > limit:
        raise ValueError("input exceeds size limit")
    return data


def check(crate_path, official, lock_path, source_dir=None):
    lock = tomllib.loads(bounded_file(lock_path, 2 * 1024 * 1024).decode("utf-8"))
    packages = [
        item
        for item in lock.get("package", [])
        if item.get("name") == "libsqlite3-sys" and item.get("version") == CRATE_VERSION
    ]
    if (
        len(packages) != 1
        or packages[0].get("source")
        != "registry+https://github.com/rust-lang/crates.io-index"
    ):
        raise ValueError("locked SQLite crate does not match the audited version")
    crate = bounded_file(crate_path, MAX_ARCHIVE)
    crate_hash = hashlib.sha256(crate).hexdigest()
    if crate_hash != packages[0].get("checksum"):
        raise ValueError("SQLite crate checksum differs from Cargo.lock")
    official_hash = hashlib.sha3_256(official).hexdigest()
    if official_hash != OFFICIAL_SHA3:
        raise ValueError("SQLite official archive hash differs from the pinned release")
    hashes = {}
    with (
        tarfile.open(fileobj=io.BytesIO(crate), mode="r:gz") as archive,
        zipfile.ZipFile(io.BytesIO(official)) as upstream,
    ):
        for name in NAMES:
            crate_name = f"libsqlite3-sys-{CRATE_VERSION}/sqlite3/{name}"
            matches = [item for item in archive.getmembers() if item.name == crate_name]
            if (
                len(matches) != 1
                or not matches[0].isfile()
                or matches[0].size > MAX_FILE
            ):
                raise ValueError("invalid SQLite crate entry")
            source = archive.extractfile(matches[0])
            if source is None:
                raise ValueError("SQLite crate entry unavailable")
            crate_bytes = source.read(MAX_FILE + 1)
            official_name = f"sqlite-amalgamation-3540100/{name}"
            entries = [
                item for item in upstream.infolist() if item.filename == official_name
            ]
            if (
                len(entries) != 1
                or entries[0].is_dir()
                or entries[0].file_size > MAX_FILE
            ):
                raise ValueError("invalid official SQLite entry")
            official_bytes = upstream.read(entries[0])
            if len(crate_bytes) > MAX_FILE or crate_bytes != official_bytes:
                raise ValueError("SQLite source differs from the official archive")
            if source_dir is not None:
                local = source_dir / name
                if (
                    not stat.S_ISREG(local.lstat().st_mode)
                    or bounded_file(local, MAX_FILE) != crate_bytes
                ):
                    raise ValueError(
                        "local SQLite source differs from the verified archive"
                    )
            hashes[name] = hashlib.sha256(crate_bytes).hexdigest()
    return {
        "sqlite_version": SQLITE_VERSION,
        "crate_version": CRATE_VERSION,
        "crate_sha256": crate_hash,
        "official_archive_sha3_256": official_hash,
        "source_sha256": hashes,
        "all_sources_match": True,
        "registry_source_matches": True if source_dir is not None else None,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--crate",
        type=Path,
        required=True,
        help="the locked libsqlite3-sys .crate archive",
    )
    parser.add_argument("--lock", type=Path, default=Path("Cargo.lock"))
    parser.add_argument(
        "--source-dir",
        type=Path,
        help="also compare the actual unpacked SQLite source directory",
    )
    parser.add_argument(
        "--output",
        type=Path,
        help="create a new JSON report without overwriting an existing file",
    )
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument(
        "--official-zip",
        type=Path,
        help="previously downloaded official release archive",
    )
    source.add_argument(
        "--download",
        action="store_true",
        help="download the fixed official HTTPS archive",
    )
    args = parser.parse_args()
    try:
        if args.download:
            with urllib.request.urlopen(OFFICIAL_URL, timeout=30) as response:
                official = response.read(MAX_ARCHIVE + 1)
            if len(official) > MAX_ARCHIVE:
                raise ValueError("official archive exceeds size limit")
        else:
            official = bounded_file(args.official_zip, MAX_ARCHIVE)
        result = check(args.crate, official, args.lock, source_dir=args.source_dir)
        text = json.dumps(result, indent=2) + "\n"
        if args.output:
            with args.output.open("x", encoding="utf-8") as destination:
                destination.write(text)
    except (
        OSError,
        ValueError,
        KeyError,
        tarfile.TarError,
        zipfile.BadZipFile,
        UnicodeError,
    ):
        print("SQLite provenance check failed; no identity claim was made.")
        return 1
    if args.output:
        print(
            "SQLite source identity check succeeded; other license review remains separate."
        )
    else:
        print(text, end="")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
