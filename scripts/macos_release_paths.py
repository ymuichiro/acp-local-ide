#!/usr/bin/env python3
"""Remap build paths and check macOS release archives for local path prefixes."""

import argparse
import os
import shlex
import subprocess
import sys
import tempfile
import zipfile
from pathlib import Path

UNSIGNED = "acp-local-ide-macos-unsigned.zip"


def path_prefixes() -> dict[str, str]:
    home = Path.home()
    workspace = Path.cwd()
    runner_temp = Path(tempfile.gettempdir())
    roots = (
        (home, "/build/home"),
        (runner_temp, "/build/temp"),
        (Path(os.environ.get("RUNNER_TEMP") or runner_temp), "/build/temp"),
        (workspace, "/build/source"),
        (Path(os.environ.get("GITHUB_WORKSPACE") or workspace), "/build/source"),
        (Path(os.environ.get("CARGO_HOME") or home / ".cargo"), "/build/cargo"),
    )
    prefixes: dict[str, str] = {}
    for directory, replacement in roots:
        for prefix in (directory.absolute(), directory.resolve()):
            if prefix == Path("/") or "\x1f" in str(prefix):
                raise ValueError("invalid root for release path remapping")
            prefixes[str(prefix)] = replacement
    return dict(sorted(prefixes.items(), key=lambda item: len(item[0])))


def build_candidate(output: Path, cargo_about: str, prefixes: dict[str, str]) -> None:
    environment = os.environ.copy()
    environment["CARGO_ENCODED_RUSTFLAGS"] = "\x1f".join(
        f"--remap-path-prefix={root}={replacement}"
        for root, replacement in prefixes.items()
    )
    # The cc crate uses shell quoting when CC_SHELL_ESCAPED_FLAGS is set.
    environment["CC_SHELL_ESCAPED_FLAGS"] = "1"
    environment["CFLAGS"] = shlex.join(
        [
            f"-ffile-prefix-map={root}={replacement}"
            for root, replacement in reversed(prefixes.items())
        ]
    )
    subprocess.run(
        [
            "make",
            "macos-candidate",
            f"MACOS_CANDIDATE_DIR={output}",
            f"CARGO_ABOUT={cargo_about}",
        ],
        env=environment,
        check=True,
    )


def check_archive(archive: Path, prefixes: dict[str, str]) -> None:
    needles = tuple(os.fsencode(value) for value in prefixes)
    with zipfile.ZipFile(archive) as package:
        for entry in package.infolist():
            data = package.read(entry)
            if any(
                needle in data or needle in os.fsencode(entry.filename)
                for needle in needles
            ):
                raise ValueError("release ZIP contains a local build path")
    print("Release ZIP passed the local build path check.")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    stages = parser.add_subparsers(dest="stage", required=True)
    build = stages.add_parser("build", help="build and check the unsigned candidate")
    build.add_argument("--output-directory", type=Path, required=True)
    build.add_argument("--cargo-about", default="cargo-about")
    check = stages.add_parser(
        "check", help="check the decompressed release ZIP entries"
    )
    check.add_argument("archive", type=Path)
    args = parser.parse_args()
    try:
        prefixes = path_prefixes()
        if args.stage == "build":
            build_candidate(args.output_directory, args.cargo_about, prefixes)
            check_archive(args.output_directory / UNSIGNED, prefixes)
        else:
            check_archive(args.archive, prefixes)
    except (
        OSError,
        ValueError,
        subprocess.CalledProcessError,
        zipfile.BadZipFile,
    ) as error:
        print(f"Release path check did not complete: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
