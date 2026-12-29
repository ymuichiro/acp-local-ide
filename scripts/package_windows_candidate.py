#!/usr/bin/env python3
"""Package the unsigned, unverified Windows x64 candidate."""

import argparse
import hashlib
import os
import struct
import sys
import zipfile
from pathlib import Path

from package_windows_preview import cli_selection_helper, read_regular, verify_pe


def package(
    executable: Path,
    inventory: Path,
    gcc_notice: Path,
    mingw_notice: Path,
    output: Path,
) -> None:
    if output.suffix.lower() != ".zip" or not output.parent.is_dir():
        raise ValueError("output must be a new .zip in an existing directory")
    binary = read_regular(executable)
    verify_pe(binary)
    if b"acp-local-ide-windows-app" not in binary:
        raise ValueError("executable is not the Windows candidate launcher")
    if b"--choose-agent" not in binary:
        raise ValueError("executable does not support CLI selection")
    for name in (
        "public/index.html",
        "public/app.mjs",
        "public/style.css",
        "public/git-review.mjs",
        "public/vendor/notelligent-ui/notelligent-ui.css",
        "public/vendor/notelligent-ui/notelligent-ui.mjs",
    ):
        if read_regular(Path(name)) not in binary:
            raise ValueError(
                f"executable does not contain current {name}; rebuild it first"
            )
    cargo_notice = read_regular(inventory)
    for label, name in (
        ("Cargo.lock", "Cargo.lock"),
        ("Cargo.toml", "Cargo.toml"),
        ("Config", "docs/licenses-windows-gnu.toml"),
    ):
        expected = f"{label} SHA-256: {hashlib.sha256(read_regular(Path(name))).hexdigest()}".encode()
        if expected not in cargo_notice:
            raise ValueError(f"license inventory does not match {name}")
    entries = {
        "acp-local-ide-windows-app.exe": binary,
        "choose-copilot-cli.cmd": cli_selection_helper("acp-local-ide-windows-app.exe"),
        "CANDIDATE-README.txt": read_regular(
            Path("docs/WINDOWS_CANDIDATE_README.ja.txt")
        ),
        "LICENSE": read_regular(Path("LICENSE")),
        "LICENSE-LUCIDE": read_regular(Path("third_party/lucide/LICENSE")),
        "THIRD-PARTY-CARGO.txt": cargo_notice,
        "THIRD-PARTY-GCC-MINGW.txt": read_regular(gcc_notice),
        "THIRD-PARTY-MINGW-W64.txt": read_regular(mingw_notice),
    }
    with output.open("xb") as destination:
        with zipfile.ZipFile(
            destination, "w", zipfile.ZIP_DEFLATED, compresslevel=6
        ) as archive:
            for name, data in sorted(entries.items()):
                entry = zipfile.ZipInfo(
                    f"acp-local-ide-windows-candidate/{name}", (2026, 1, 1, 0, 0, 0)
                )
                entry.compress_type = zipfile.ZIP_DEFLATED
                archive.writestr(entry, data)
        destination.flush()
        os.fsync(destination.fileno())


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--exe", type=Path, required=True)
    parser.add_argument("--inventory", type=Path, required=True)
    parser.add_argument("--gcc-notice", type=Path, required=True)
    parser.add_argument("--mingw-notice", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    try:
        package(
            args.exe, args.inventory, args.gcc_notice, args.mingw_notice, args.output
        )
    except (OSError, ValueError, struct.error, zipfile.BadZipFile) as error:
        print(f"Windows candidate archive was not completed: {error}", file=sys.stderr)
        return 1
    print(
        f"Unsigned Windows candidate created at {args.output}; Windows execution remains unverified."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
