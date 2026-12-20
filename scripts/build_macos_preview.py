#!/usr/bin/env python3
"""Create an isolated macOS preview without Developer ID signing; never overwrite one."""

import argparse
import hashlib
import os
import plistlib
import re
import shutil
import stat
import sys
import tomllib
from pathlib import Path

from check_lucide_icons import ROOT, load_sources, sprite, sprite_bounds
from inventory_ui_assets import read_regular
from macos_app_icon import compile_app_icon

CARGO_NOTICE = ROOT / "docs/macos-cargo-license-inventory.txt"


def package_version() -> str:
    with (ROOT / "Cargo.toml").open("rb") as source:
        version = tomllib.load(source)["package"]["version"]
    if not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError("the package version must use three numeric components")
    return version


def checked_cargo_notice() -> bytes:
    notice = read_regular(CARGO_NOTICE)
    if not notice.startswith(
        b"Third-party Cargo license inventory for a development preview\n"
    ):
        raise ValueError("the macOS preview needs a complete Cargo license inventory")
    for label, name in (
        ("Cargo.lock", "Cargo.lock"),
        ("Cargo.toml", "Cargo.toml"),
        ("Config", "docs/licenses-macos.toml"),
    ):
        fingerprint = hashlib.sha256(read_regular(ROOT / name)).hexdigest()
        if f"{label} SHA-256: {fingerprint}\n".encode() not in notice:
            raise ValueError(f"macOS Cargo notice does not match {name}")
    return notice


def copy_app_license(resources: Path) -> None:
    source_path = Path(__file__).resolve().parent.parent / "LICENSE"
    source_fd = os.open(source_path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(source_fd, "rb") as source_file:
        before = os.fstat(source_file.fileno())
        if not stat.S_ISREG(before.st_mode) or before.st_size > 65536:
            raise ValueError("app license must be a regular file of at most 64 KiB")
        text = source_file.read(65537)
        after = os.fstat(source_file.fileno())
        if (
            before.st_dev,
            before.st_ino,
            before.st_size,
            before.st_mtime_ns,
            before.st_ctime_ns,
        ) != (
            after.st_dev,
            after.st_ino,
            after.st_size,
            after.st_mtime_ns,
            after.st_ctime_ns,
        ) or len(text) != before.st_size:
            raise ValueError("app license changed while the preview bundle was copied")
    with (resources / "LICENSE").open("xb") as target:
        target.write(text)
        target.flush()
        os.fsync(target.fileno())


def verified_lucide_notice() -> tuple[bytes, bytes]:
    manifest, sources = load_sources()
    expected = sprite(manifest, sources)
    page = read_regular(ROOT / "public" / "index.html").decode("utf-8")
    start, end = sprite_bounds(page)
    if page[start:end] != expected:
        raise ValueError("inline Lucide sprite does not match the pinned source")
    return sources["LICENSE"], expected.encode("utf-8")


def binary_contains(source, needle: bytes) -> bool:
    tail = b""
    while chunk := source.read(1024 * 1024):
        current = tail + chunk
        if needle in current:
            return True
        tail = current[-(len(needle) - 1) :]
    return False


def build(binary: Path, output: Path) -> None:
    binary = binary.absolute()
    output = output.absolute()
    if output.suffix != ".app" or not output.parent.is_dir():
        raise ValueError("output must be a new .app in an existing directory")
    version = package_version()
    lucide_license, expected_sprite = verified_lucide_notice()
    cargo_notice = checked_cargo_notice()
    source_fd = os.open(binary, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(source_fd, "rb") as source_file:
        source = os.fstat(source_file.fileno())
        if not stat.S_ISREG(source.st_mode) or source.st_mode & 0o111 == 0:
            raise ValueError("binary must be an executable regular file, not a link")
        if not binary_contains(source_file, expected_sprite):
            raise ValueError(
                "binary does not contain the verified Lucide sprite; rebuild it first"
            )
        source_file.seek(0)
        # mkdir is exclusive. A partial bundle remains available for inspection
        # if any following step fails; it is never a signed release.
        output.mkdir(mode=0o755)
        contents = output / "Contents"
        macos = contents / "MacOS"
        resources = contents / "Resources"
        macos.mkdir(parents=True, mode=0o755)
        resources.mkdir(mode=0o755)
        executable = macos / "acp-local-ide-preview-app"
        with executable.open("xb") as target:
            shutil.copyfileobj(source_file, target)
            target.flush()
            os.fsync(target.fileno())
        after = os.fstat(source_file.fileno())
        if (
            source.st_dev,
            source.st_ino,
            source.st_size,
            source.st_mtime_ns,
            source.st_ctime_ns,
        ) != (
            after.st_dev,
            after.st_ino,
            after.st_size,
            after.st_mtime_ns,
            after.st_ctime_ns,
        ) or executable.stat().st_size != source.st_size:
            raise ValueError("binary changed while the preview bundle was copied")
    executable.chmod(0o755)
    info = {
        "CFBundleDisplayName": "ACP Local IDE Preview",
        "CFBundleExecutable": executable.name,
        "CFBundleIdentifier": "local.acp-local-ide.preview",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "ACP Local IDE Preview",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": "1",
        "NSHighResolutionCapable": True,
        "NSPrincipalClass": "NSApplication",
    }
    note = (
        "ACP Local IDE 開発プレビュー\n"
        "このアプリは Developer ID 未署名・未公証の試作品です。実利用データには使用しないでください。\n"
        "Google Chrome と利用者が用意した Copilot CLI が別途必要です。\n"
        "自動検出できない CLI はアプリメニューから実行ファイルを選択できます。\n"
        "旧 SQLite 形式は起動時の確認後にバックアップして更新します。\n"
        "アプリと画面アイコンのライセンス: このフォルダーの LICENSE と LICENSE-LUCIDE\n"
        "Cargo 依存通知は THIRD-PARTY-CARGO.txt に含まれます。\n"
        "開発用保存先: ~/Library/Application Support/acp-local-ide-desktop-preview\n"
        "終了: メニューバーの「ACP Local IDE プレビューを終了」\n"
        "停止済み合成データの保守: Contents/MacOS/acp-local-ide-preview-app --help\n"
        "正式配布物ではありません。\n"
    )
    with (resources / "PREVIEW-README.txt").open("x", encoding="utf-8") as target:
        target.write(note)
    copy_app_license(resources)
    with (resources / "LICENSE-LUCIDE").open("xb") as target:
        target.write(lucide_license)
        target.flush()
        os.fsync(target.fileno())
    with (resources / "THIRD-PARTY-CARGO.txt").open("xb") as target:
        target.write(cargo_notice)
        target.flush()
        os.fsync(target.fileno())
    info.update(compile_app_icon(resources))
    # Publish the manifest only after the executable, notice, and license exist.
    partial = contents / ".Info.plist.partial"
    with partial.open("xb") as target:
        plistlib.dump(info, target, sort_keys=True)
        target.flush()
        os.fsync(target.fileno())
    os.link(partial, contents / "Info.plist", follow_symlinks=False)
    partial.unlink()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("the macOS preview bundle must be prepared on macOS")
    try:
        build(args.binary, args.output)
    except (OSError, ValueError) as error:
        print(f"Preview bundle was not completed: {error}", file=sys.stderr)
        return 1
    print(
        f"Development preview without Developer ID signing or notarization created at {os.fspath(args.output)}"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
