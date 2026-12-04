#!/usr/bin/env python3
"""Build an unsigned, clearly labelled macOS distribution candidate."""

import argparse
import os
import plistlib
import re
import shutil
import stat
import subprocess
import sys
import tomllib
from pathlib import Path

from build_macos_preview import (
    binary_contains,
    copy_app_license,
    verified_lucide_notice,
)
from macos_app_icon import compile_app_icon
from macos_distribution import ROOT, complete_cargo_notice


def build(binary: Path, output: Path, cargo_about: str) -> None:
    binary = binary.absolute()
    output = output.absolute()
    if output.suffix != ".app" or not output.parent.is_dir():
        raise ValueError("output must be a new .app in an existing directory")
    with (ROOT / "Cargo.toml").open("rb") as source:
        version = tomllib.load(source)["package"]["version"]
    if not isinstance(version, str) or not re.fullmatch(r"\d+\.\d+\.\d+", version):
        raise ValueError("the package version must use three numeric components")
    lucide_license, _ = verified_lucide_notice()
    notice = complete_cargo_notice(cargo_about)
    if not notice or notice.startswith(b"INCOMPLETE THIRD-PARTY CARGO NOTICES"):
        raise ValueError("the candidate requires a source-attributed Cargo inventory")
    fd = os.open(binary, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as source:
        before = os.fstat(source.fileno())
        if not stat.S_ISREG(before.st_mode) or before.st_mode & 0o111 == 0:
            raise ValueError("binary must be an executable regular file")
        # These are the primary existing UI assets. This detects stale UI
        # bundles, but does not prove all Rust sources match the binary.
        for name in ("public/index.html", "public/app.mjs", "public/style.css"):
            source.seek(0)
            if not binary_contains(source, (ROOT / name).read_bytes()):
                raise ValueError(
                    f"binary does not contain current {name}; rebuild it first"
                )
        result = subprocess.run(
            [str(binary), "--version"],
            capture_output=True,
            text=True,
            check=True,
            timeout=10,
        )
        if (
            result.stdout.strip()
            != f"acp-local-ide candidate {version} (acp-local-ide-app)"
        ):
            raise ValueError("binary is not the matching macOS candidate launcher")
        help_result = subprocess.run(
            [str(binary), "--help"],
            capture_output=True,
            text=True,
            check=True,
            timeout=10,
        )
        if (
            "--backup-preview" in help_result.stdout
            or "--restore-preview" in help_result.stdout
            or "JSONL" not in help_result.stdout
        ):
            raise ValueError(
                "candidate help must keep JSONL history export and omit whole-store backup/restore"
            )
        source.seek(0)
        # A failed build leaves a new incomplete directory for inspection;
        # never overwrite an existing app or silently publish a partial one.
        output.mkdir(mode=0o755)
        contents = output / "Contents"
        macos = contents / "MacOS"
        resources = contents / "Resources"
        macos.mkdir(parents=True, mode=0o755)
        resources.mkdir(mode=0o755)
        executable = macos / "acp-local-ide-app"
        with executable.open("xb") as target:
            shutil.copyfileobj(source, target)
            target.flush()
            os.fsync(target.fileno())
        after = os.fstat(source.fileno())

        def identity(item):
            return (
                item.st_dev,
                item.st_ino,
                item.st_size,
                item.st_mtime_ns,
                item.st_ctime_ns,
            )

        if (
            identity(before) != identity(after)
            or executable.stat().st_size != before.st_size
        ):
            raise ValueError("binary changed while creating the candidate")
    executable.chmod(0o755)
    copy_app_license(resources)
    (resources / "LICENSE-LUCIDE").write_bytes(lucide_license)
    (resources / "THIRD-PARTY-CARGO.txt").write_bytes(notice)
    (resources / "CANDIDATE-README.txt").write_text(
        "acp-local-ide 配布候補\n"
        "これは未署名・未公証の検証用候補で、正式版ではありません。\n"
        "保存データ全体のバックアップ・復元機能はありません。会話記録は画面から JSONL で書き出してください。\n"
        "JSONL に設定、Copilot CLI 側の会話・認証情報は含まれません。\n"
        "実利用データでの動作は未検証です。重要なデータには使用しないでください。\n"
        "通常の Google Chrome と、別途インストール・認証した Copilot CLI が必要です。\n"
        "CLI が Node.js を必要とする場合は別途用意してください。\n"
        "自動検出できない CLI はアプリメニューから実行ファイルを選択できます。\n"
        "既存プレビューと同じ保存先を使います。終了はアプリメニューを選択してください。\n"
        "LICENSE、LICENSE-LUCIDE、THIRD-PARTY-CARGO.txt は同じフォルダーにあります。\n",
        encoding="utf-8",
    )
    info = {
        "CFBundleDisplayName": "acp-local-ide Candidate",
        "CFBundleExecutable": executable.name,
        "CFBundleIdentifier": "com.ymuichiro.acplocalide",
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": "acp-local-ide Candidate",
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version,
        "CFBundleVersion": version,
        "NSHighResolutionCapable": True,
        "NSPrincipalClass": "NSApplication",
    }
    info.update(compile_app_icon(resources))
    # The manifest is written last so incomplete output is not an app bundle.
    with (contents / "Info.plist").open("xb") as target:
        plistlib.dump(info, target, sort_keys=True)
        target.flush()
        os.fsync(target.fileno())


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument("--cargo-about", default="cargo-about")
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("the macOS candidate must be prepared on macOS")
    try:
        build(args.binary, args.output, args.cargo_about)
    except (OSError, ValueError, KeyError, subprocess.SubprocessError) as error:
        print(f"Candidate was not completed: {error}", file=sys.stderr)
        return 1
    print(f"Unsigned, unnotarized distribution candidate created at {args.output}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
