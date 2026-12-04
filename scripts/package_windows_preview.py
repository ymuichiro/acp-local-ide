#!/usr/bin/env python3
"""Package an unsigned, unverified Windows x64 development preview."""

import argparse
import hashlib
import os
import stat
import struct
import sys
import zipfile
from pathlib import Path

MAX_INPUT = 256 * 1024 * 1024


def cli_selection_helper(executable: str) -> bytes:
    if executable not in {
        "acp-local-ide-windows-preview.exe",
        "acp-local-ide-windows-app.exe",
    }:
        raise ValueError("unexpected launcher name")
    return (
        f'@echo off\r\n"%~dp0{executable}" --choose-agent\r\n'
        "if errorlevel 1 (\r\n"
        "  echo Could not start acp-local-ide. Close any running copy and try again.\r\n"
        "  pause\r\n"
        ")\r\n"
    ).encode("ascii")


def read_regular(path: Path) -> bytes:
    before_path = path.lstat()
    if not stat.S_ISREG(before_path.st_mode) or before_path.st_size > MAX_INPUT:
        raise ValueError(f"input is not a bounded regular file: {path}")
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0)
    with os.fdopen(os.open(path, flags), "rb") as source:
        before = os.fstat(source.fileno())
        data = source.read(MAX_INPUT + 1)
        after = os.fstat(source.fileno())

    def identity(info):
        return (info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns)

    if (
        identity(before_path) != identity(before)
        or identity(before) != identity(after)
        or len(data) != before.st_size
    ):
        raise ValueError(f"input changed during packaging: {path}")
    return data


def verify_pe(binary: bytes) -> None:
    if len(binary) < 64 or binary[:2] != b"MZ":
        raise ValueError("not a Windows executable")
    offset = struct.unpack_from("<I", binary, 60)[0]
    if offset > len(binary) - 26 or binary[offset : offset + 4] != b"PE\0\0":
        raise ValueError("invalid PE header")
    machine = struct.unpack_from("<H", binary, offset + 4)[0]
    optional = struct.unpack_from("<H", binary, offset + 24)[0]
    if machine != 0x8664 or optional != 0x20B:
        raise ValueError("the preview requires an x64 PE32+ executable")


def package(
    executable: Path,
    inventory: Path,
    zig_license: Path,
    mingw_license: Path,
    output: Path,
) -> None:
    if output.suffix.lower() != ".zip" or not output.parent.is_dir():
        raise ValueError("output must be a new .zip in an existing directory")
    binary = read_regular(executable)
    verify_pe(binary)
    if b"--choose-agent" not in binary:
        raise ValueError("executable does not support CLI selection")
    cargo_notice = read_regular(inventory)
    for name in ("Cargo.lock", "Cargo.toml"):
        expected = f"{name} SHA-256: {hashlib.sha256(read_regular(Path(name))).hexdigest()}".encode()
        if expected not in cargo_notice:
            raise ValueError(f"license inventory does not match {name}")
    entries = {
        "acp-local-ide-windows-preview.exe": binary,
        "choose-copilot-cli.cmd": cli_selection_helper(
            "acp-local-ide-windows-preview.exe"
        ),
        "PREVIEW-README.txt": read_regular(Path("docs/WINDOWS_PREVIEW_README.ja.txt")),
        "LICENSE": read_regular(Path("LICENSE")),
        "LICENSE-LUCIDE": read_regular(Path("third_party/lucide/LICENSE")),
        "THIRD-PARTY-CARGO.txt": cargo_notice,
        "LICENSE-ZIG": read_regular(zig_license),
        "LICENSE-MINGW-W64": read_regular(mingw_license),
    }
    # Failed writes leave a partial new archive for inspection; never replace
    # an existing distribution or silently include unrelated workspace files.
    with output.open("xb") as destination:
        with zipfile.ZipFile(
            destination, "w", zipfile.ZIP_DEFLATED, compresslevel=6
        ) as archive:
            for name, data in sorted(entries.items()):
                entry = zipfile.ZipInfo(
                    f"acp-local-ide-windows-preview/{name}", (2026, 1, 1, 0, 0, 0)
                )
                entry.compress_type = zipfile.ZIP_DEFLATED
                archive.writestr(entry, data)
        destination.flush()
        os.fsync(destination.fileno())


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--inventory", type=Path, required=True)
    parser.add_argument("--zig-license", type=Path, required=True)
    parser.add_argument("--mingw-license", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        package(
            args.exe, args.inventory, args.zig_license, args.mingw_license, args.output
        )
    except (OSError, ValueError, struct.error, zipfile.BadZipFile) as error:
        print(f"Windows preview archive was not completed: {error}", file=sys.stderr)
        return 1
    print(
        f"Unsigned Windows development preview created at {args.output}; Windows execution remains unverified."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
