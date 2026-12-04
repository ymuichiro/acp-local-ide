#!/usr/bin/env python3
"""Package an unsigned macOS development preview without overwriting files."""

import argparse
import hashlib
import os
import plistlib
import stat
import sys
import zipfile
from pathlib import Path

from build_macos_preview import checked_cargo_notice
from macos_app_icon import ICON_FILES
from macos_distribution import installation_readme

FILES = ICON_FILES | {
    "Contents/Info.plist",
    "Contents/MacOS/acp-local-ide-preview-app",
    "Contents/Resources/PREVIEW-README.txt",
    "Contents/Resources/LICENSE",
    "Contents/Resources/LICENSE-LUCIDE",
    "Contents/Resources/THIRD-PARTY-CARGO.txt",
}
DIRECTORIES = {"Contents", "Contents/MacOS", "Contents/Resources"}
MAX_FILE_BYTES = 512 * 1024 * 1024


def package(bundle: Path, output: Path) -> None:
    bundle = bundle.absolute()
    output = output.absolute()
    bundle_info = bundle.lstat()
    if bundle.suffix != ".app" or not stat.S_ISDIR(bundle_info.st_mode):
        raise ValueError("bundle must be a real .app directory")
    parent = output.parent.resolve(strict=True)
    if (
        not parent.is_dir()
        or parent == bundle.resolve()
        or bundle.resolve() in parent.parents
    ):
        raise ValueError("output must be outside the bundle in an existing directory")
    if output.suffix != ".zip":
        raise ValueError("output must use the .zip extension")

    observed_files: set[str] = set()
    observed_dirs: set[str] = set()
    for root, directories, files in os.walk(bundle, followlinks=False):
        for name in directories:
            path = Path(root) / name
            info = path.lstat()
            if not stat.S_ISDIR(info.st_mode):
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
        raise ValueError("bundle contents differ from the expected preview")
    with (bundle / "Contents/Info.plist").open("rb") as info_file:
        info = plistlib.load(info_file)
    if (
        not isinstance(info, dict)
        or info.get("CFBundleIdentifier") != "local.acp-local-ide.preview"
        or info.get("CFBundleExecutable") != "acp-local-ide-preview-app"
        or info.get("CFBundlePackageType") != "APPL"
    ):
        raise ValueError("bundle manifest is not the development preview")
    expected_notice = checked_cargo_notice()
    notice_digest = hashlib.sha256(expected_notice).digest()
    readme = (
        "このアプリは Developer ID 未署名・未公証の開発プレビューです。\n\n".encode()
        + installation_readme(bundle)
    )
    if len(readme) > 64 * 1024:
        raise ValueError("distribution README is too large")

    # A partial archive remains for inspection if writing fails. It is never
    # merged into or substituted for an existing file.
    with output.open("xb") as destination:
        with zipfile.ZipFile(
            destination, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=6
        ) as archive:
            for relative in sorted(FILES):
                path = bundle / relative
                descriptor = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
                with os.fdopen(descriptor, "rb") as source:
                    before = os.fstat(source.fileno())
                    if (
                        not stat.S_ISREG(before.st_mode)
                        or before.st_size > MAX_FILE_BYTES
                    ):
                        raise ValueError("bundle entry changed before packaging")
                    executable = relative == "Contents/MacOS/acp-local-ide-preview-app"
                    if executable and before.st_mode & 0o111 == 0:
                        raise ValueError("preview executable has no execute bit")
                    entry = zipfile.ZipInfo(
                        f"{bundle.name}/{relative}", (2026, 1, 1, 0, 0, 0)
                    )
                    entry.create_system = 3
                    entry.compress_type = zipfile.ZIP_DEFLATED
                    entry.external_attr = (
                        stat.S_IFREG | (0o755 if executable else 0o644)
                    ) << 16
                    digest = (
                        hashlib.sha256()
                        if relative.endswith("/THIRD-PARTY-CARGO.txt")
                        else None
                    )
                    with archive.open(entry, "w") as target:
                        remaining = before.st_size
                        while remaining:
                            chunk = source.read(min(1024 * 1024, remaining))
                            if not chunk:
                                raise ValueError(
                                    "bundle entry became shorter while packaging"
                                )
                            target.write(chunk)
                            if digest is not None:
                                digest.update(chunk)
                            remaining -= len(chunk)
                        if source.read(1):
                            raise ValueError("bundle entry grew while packaging")
                    after = os.fstat(source.fileno())

                    def signature(info):
                        return (
                            info.st_dev,
                            info.st_ino,
                            info.st_size,
                            info.st_mtime_ns,
                            info.st_ctime_ns,
                        )

                    if signature(before) != signature(after):
                        raise ValueError("bundle entry changed while packaging")
                    if digest is not None and (
                        before.st_size != len(expected_notice)
                        or digest.digest() != notice_digest
                    ):
                        raise ValueError(
                            "bundle Cargo notice does not match the checked inventory"
                        )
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
        raise ValueError("bundle changed while packaging")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bundle", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("the macOS preview archive must be prepared on macOS")
    try:
        package(args.bundle, args.output)
    except (OSError, ValueError, zipfile.BadZipFile) as error:
        print(f"Preview archive was not completed: {error}", file=sys.stderr)
        return 1
    print(f"Unsigned, unnotarized development preview created at {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
