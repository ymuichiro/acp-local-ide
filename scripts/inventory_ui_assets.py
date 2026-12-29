#!/usr/bin/env python3
"""Inventory the Unix UI sprite; this does not establish authorship or license."""

import argparse
import hashlib
import json
import os
import re
import stat
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
INPUTS = (
    "public/index.html",
    "public/style.css",
    "public/app.mjs",
    "public/git-review.mjs",
    "public/vendor/notelligent-ui/notelligent-ui.css",
    "public/vendor/notelligent-ui/notelligent-ui.mjs",
    "public/replay-comparison.mjs",
    "public/replay-library.mjs",
    "public/media-recovery.mjs",
    "dev-web/index.html",
    "dev-web/style.css",
    "dev-web/app.mjs",
)
ASSET_SUFFIXES = {
    ".svg",
    ".png",
    ".jpg",
    ".jpeg",
    ".gif",
    ".webp",
    ".avif",
    ".ico",
    ".bmp",
    ".woff",
    ".woff2",
    ".ttf",
    ".otf",
}
SYMBOL = re.compile(
    r'<symbol\b[^>]*\bid="(i-[a-z0-9-]+)"[^>]*>.*?</symbol\s*>', re.DOTALL
)
USE = re.compile(r'<use\b[^>]*\bhref="#(i-[a-z0-9-]+)"', re.DOTALL)


def read_regular(path: Path, limit: int = 2 * 1024 * 1024) -> bytes:
    if not hasattr(os, "O_NOFOLLOW"):
        raise ValueError("this inventory requires no-follow file support")
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, "rb") as source:
        before = os.fstat(source.fileno())
        if not stat.S_ISREG(before.st_mode) or before.st_size > limit:
            raise ValueError(f"invalid inventory input: {path.name}")
        value = source.read(limit + 1)
        after = os.fstat(source.fileno())

        def identity(item):
            return (
                item.st_dev,
                item.st_ino,
                item.st_size,
                item.st_mtime_ns,
                item.st_ctime_ns,
            )

        if identity(before) != identity(after) or len(value) != before.st_size:
            raise ValueError(f"inventory input changed: {path.name}")
        return value


def inventory() -> dict:
    inputs = {name: read_regular(ROOT / name) for name in INPUTS}
    html = inputs["public/index.html"].decode("utf-8")
    matches = list(SYMBOL.finditer(html))
    if len(matches) != len(re.findall(r"<symbol\b", html)) or len(matches) != len(
        re.findall(r"</symbol\s*>", html)
    ):
        raise ValueError("unsupported or incomplete inline symbol")
    symbols = {
        match.group(1): hashlib.sha256(match.group(0).encode("utf-8")).hexdigest()
        for match in matches
    }
    if not symbols or len(symbols) != len(matches):
        raise ValueError("empty or duplicate symbol inventory")
    uses = sorted(set(USE.findall(html)))
    if not set(uses).issubset(symbols):
        raise ValueError("HTML references an unknown icon symbol")
    files = []
    entries = 0

    def fail_walk(error):
        raise error

    for directory in (ROOT / "public", ROOT / "dev-web"):
        if not stat.S_ISDIR(directory.lstat().st_mode):
            raise ValueError("UI directory is not a real directory")
        for current, directories, names in os.walk(
            directory, followlinks=False, onerror=fail_walk
        ):
            for name in directories + names:
                entries += 1
                if entries > 10_000:
                    raise ValueError("UI directory entry limit exceeded")
                path = Path(current) / name
                metadata = path.lstat()
                if stat.S_ISLNK(metadata.st_mode):
                    raise ValueError("linked UI paths are not supported")
                if path.suffix.lower() in ASSET_SUFFIXES:
                    if not stat.S_ISREG(metadata.st_mode):
                        raise ValueError("invalid standalone UI asset")
                    files.append(path.relative_to(ROOT).as_posix())
    return {
        "schemaVersion": 1,
        "scope": "checked-in UI files only; inventory does not establish origin, authorship or licensing",
        "inputSha256": {
            name: hashlib.sha256(value).hexdigest() for name, value in inputs.items()
        },
        "inlineSymbolSha256": dict(sorted(symbols.items())),
        "staticHtmlUses": uses,
        "standaloneAssetFilesByExtension": sorted(files),
        "limitations": [
            "Dynamic icon references and runtime content are not fully enumerated.",
            "Repository documentation and release dependencies require separate review.",
        ],
    }


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    group = parser.add_mutually_exclusive_group()
    group.add_argument(
        "--output", type=Path, help="create a new inventory without replacing a file"
    )
    group.add_argument(
        "--check", type=Path, help="compare a previously recorded inventory"
    )
    args = parser.parse_args()
    try:
        result = inventory()
        if args.check:
            expected = json.loads(read_regular(args.check).decode("utf-8"))
            if expected != result:
                raise ValueError("UI inventory changed")
            print(
                "UI inventory matches; provenance and licensing still require review."
            )
        else:
            encoded = json.dumps(result, ensure_ascii=False, indent=2) + "\n"
            if args.output:
                with args.output.open("x", encoding="utf-8") as target:
                    target.write(encoded)
            else:
                print(encoded, end="")
        return 0
    except (OSError, UnicodeError, ValueError, json.JSONDecodeError) as error:
        print(f"UI inventory failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
