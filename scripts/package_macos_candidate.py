#!/usr/bin/env python3
"""Package the unsigned macOS candidate with only its expected files."""

import argparse
import hashlib
import os
import stat
import subprocess
import sys
import zipfile
from pathlib import Path

from macos_app_icon import ICON_FILES
from macos_distribution import (
    ROOT,
    candidate_details,
    check_notices,
    installation_readme,
)

FILES = ICON_FILES | {
    "Contents/Info.plist",
    "Contents/MacOS/acp-local-ide-app",
    "Contents/Resources/CANDIDATE-README.txt",
    "Contents/Resources/LICENSE",
    "Contents/Resources/LICENSE-LUCIDE",
    "Contents/Resources/THIRD-PARTY-CARGO.txt",
}
DIRECTORIES = {"Contents", "Contents/MacOS", "Contents/Resources"}
MAX_FILE_BYTES = 512 * 1024 * 1024


def package(bundle: Path, output: Path, cargo_about: str) -> None:
    bundle = bundle.absolute()
    output = output.absolute()
    bundle_info = bundle.lstat()
    if not stat.S_ISDIR(bundle_info.st_mode) or bundle.suffix != ".app":
        raise ValueError("bundle must be a real .app directory")
    parent = output.parent.resolve(strict=True)
    if (
        output.suffix != ".zip"
        or not parent.is_dir()
        or parent == bundle.resolve()
        or bundle.resolve() in parent.parents
    ):
        raise ValueError("output must be a new .zip outside the application")
    if candidate_details(bundle)["identifier"] != "com.ymuichiro.acplocalide":
        raise ValueError("bundle is not the macOS candidate")
    expected_resources = {
        "Contents/Resources/THIRD-PARTY-CARGO.txt": check_notices(bundle, cargo_about),
        "Contents/Resources/LICENSE": (ROOT / "LICENSE").read_bytes(),
        "Contents/Resources/LICENSE-LUCIDE": (
            ROOT / "third_party/lucide/LICENSE"
        ).read_bytes(),
    }
    instructions = installation_readme(bundle)
    if not instructions or len(instructions) > 64 * 1024:
        raise ValueError("distribution README is missing or too large")
    readme = "このアプリは未署名・未公証の検証用候補です。\n\n".encode() + instructions

    observed_files = set()
    observed_dirs = set()
    for root, directories, files in os.walk(bundle, followlinks=False):
        for name in directories:
            path = Path(root) / name
            if not stat.S_ISDIR(path.lstat().st_mode):
                raise ValueError("bundle contains a link or non-directory")
            observed_dirs.add(path.relative_to(bundle).as_posix())
        for name in files:
            path = Path(root) / name
            info = path.lstat()
            if not stat.S_ISREG(info.st_mode) or info.st_size > MAX_FILE_BYTES:
                raise ValueError(
                    "bundle contains a link, special file, or oversized file"
                )
            observed_files.add(path.relative_to(bundle).as_posix())
    if observed_files != FILES or observed_dirs != DIRECTORIES:
        raise ValueError("bundle contents differ from the expected unsigned candidate")

    # The output is exclusively created; failed writes leave it for inspection.
    with output.open("xb") as destination:
        with zipfile.ZipFile(
            destination, "w", zipfile.ZIP_DEFLATED, compresslevel=6
        ) as archive:
            for relative in sorted(FILES):
                path = bundle / relative
                fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                with os.fdopen(fd, "rb") as source:
                    before = os.fstat(source.fileno())
                    if (
                        not stat.S_ISREG(before.st_mode)
                        or before.st_size > MAX_FILE_BYTES
                    ):
                        raise ValueError("candidate entry changed before packaging")
                    executable = relative == "Contents/MacOS/acp-local-ide-app"
                    if executable and before.st_mode & 0o111 == 0:
                        raise ValueError("candidate executable has no execute bit")
                    entry = zipfile.ZipInfo(
                        f"{bundle.name}/{relative}", (2026, 1, 1, 0, 0, 0)
                    )
                    entry.create_system = 3
                    entry.compress_type = zipfile.ZIP_DEFLATED
                    entry.external_attr = (
                        stat.S_IFREG | (0o755 if executable else 0o644)
                    ) << 16
                    expected = expected_resources.get(relative)
                    digest = hashlib.sha256() if expected is not None else None
                    with archive.open(entry, "w") as target:
                        remaining = before.st_size
                        while remaining:
                            chunk = source.read(min(1024 * 1024, remaining))
                            if not chunk:
                                raise ValueError("candidate entry became shorter")
                            target.write(chunk)
                            if digest is not None:
                                digest.update(chunk)
                            remaining -= len(chunk)
                        if source.read(1):
                            raise ValueError("candidate entry grew during packaging")
                    after = os.fstat(source.fileno())

                    def identity(info):
                        return (
                            info.st_dev,
                            info.st_ino,
                            info.st_size,
                            info.st_mtime_ns,
                            info.st_ctime_ns,
                        )

                    if identity(before) != identity(after):
                        raise ValueError("candidate entry changed during packaging")
                    if (
                        expected is not None
                        and digest is not None
                        and (
                            before.st_size != len(expected)
                            or digest.digest() != hashlib.sha256(expected).digest()
                        )
                    ):
                        raise ValueError("candidate notices changed during packaging")
            entry = zipfile.ZipInfo("README.txt", (2026, 1, 1, 0, 0, 0))
            entry.create_system = 3
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.external_attr = (stat.S_IFREG | 0o644) << 16
            archive.writestr(entry, readme)
        destination.flush()
        os.fsync(destination.fileno())
    after_bundle = bundle.lstat()
    if (bundle_info.st_dev, bundle_info.st_ino) != (
        after_bundle.st_dev,
        after_bundle.st_ino,
    ):
        raise ValueError("candidate bundle changed during packaging")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--cargo-about", default="cargo-about")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("the macOS candidate archive must be prepared on macOS")
    try:
        package(args.bundle, args.output, args.cargo_about)
    except (
        OSError,
        ValueError,
        subprocess.SubprocessError,
        zipfile.BadZipFile,
    ) as error:
        print(f"Candidate archive was not completed: {error}", file=sys.stderr)
        return 1
    print(f"Unsigned, unnotarized candidate archive created at {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
