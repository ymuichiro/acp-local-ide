#!/usr/bin/env python3
"""Check the inline sprite against pinned Lucide files and their notices."""

import argparse
import hashlib
import html
import json
import re
import sys
import urllib.request
import xml.etree.ElementTree as ET
from pathlib import Path

from inventory_ui_assets import read_regular

ROOT = Path(__file__).resolve().parent.parent
VENDOR = ROOT / "third_party" / "lucide"
COMMIT = "03f11e2d6adc319ea21e9a1d5820a99cd3767257"
LICENSE_SHA256 = "b495047bd93a9b06913511076f504daba17d5bbeb3e0650f3bb53a4220329c57"
SVG_NS = "{http://www.w3.org/2000/svg}"
SPRITE_OPEN = '<svg class="icon-sprite" xmlns="http://www.w3.org/2000/svg" aria-hidden="true" focusable="false">'
SPRITE_CLOSE = "</svg>"
ATTRS = {
    "path": {"d"},
    "circle": {"cx", "cy", "r"},
    "rect": {"x", "y", "width", "height", "rx", "ry"},
}


def icon_body(data: bytes) -> str:
    if b"<!" in data or b"<?" in data:
        raise ValueError("SVG declarations are not supported")
    root = ET.fromstring(data)
    expected_root = {
        "width": "24",
        "height": "24",
        "viewBox": "0 0 24 24",
        "fill": "none",
        "stroke": "currentColor",
        "stroke-width": "2",
        "stroke-linecap": "round",
        "stroke-linejoin": "round",
    }
    if (
        root.tag != SVG_NS + "svg"
        or root.attrib != expected_root
        or (root.text or "").strip()
    ):
        raise ValueError("unexpected SVG root")
    children = []
    for child in root:
        tag = child.tag.removeprefix(SVG_NS)
        if (
            child.tag != SVG_NS + tag
            or tag not in ATTRS
            or len(child)
            or (child.text or "").strip()
            or (child.tail or "").strip()
            or not child.attrib
            or not set(child.attrib).issubset(ATTRS[tag])
        ):
            raise ValueError("unexpected SVG element")
        attributes = []
        for key, value in child.attrib.items():
            if not re.fullmatch(r"[A-Za-z0-9.,+\-\s]+", value):
                raise ValueError("unexpected SVG attribute value")
            attributes.append(f' {key}="{html.escape(value, quote=True)}"')
        children.append(f"<{tag}{''.join(attributes)}/>")
    if not children:
        raise ValueError("empty SVG")
    return "".join(children)


def load_sources() -> tuple[dict, dict[str, bytes]]:
    manifest = json.loads(read_regular(VENDOR / "provenance.json", 65536))
    if (
        not isinstance(manifest, dict)
        or manifest.get("release") != "1.62.0"
        or manifest.get("commit") != COMMIT
        or manifest.get("upstream") != "https://github.com/lucide-icons/lucide"
    ):
        raise ValueError("unexpected Lucide source")
    mapping, hashes = manifest.get("icons"), manifest.get("sha256")
    if (
        not isinstance(mapping, dict)
        or len(mapping) != 32
        or not isinstance(hashes, dict)
    ):
        raise ValueError("invalid Lucide manifest")
    if any(
        not isinstance(name, str)
        or not re.fullmatch(r"[a-z0-9-]+", name)
        or not isinstance(source, str)
        or not re.fullmatch(r"[a-z0-9-]+", source)
        for name, source in mapping.items()
    ):
        raise ValueError("invalid icon name")
    names = {f"{name}.svg" for name in mapping.values()}
    if len(names) != len(mapping) or set(hashes) != names | {"LICENSE"}:
        raise ValueError("Lucide file set does not match the icon mapping")
    if hashes["LICENSE"] != LICENSE_SHA256:
        raise ValueError("unexpected Lucide license")
    sources = {}
    for name in sorted(hashes):
        path = VENDOR / name if name == "LICENSE" else VENDOR / "icons" / name
        data = read_regular(path, 65536)
        if hashlib.sha256(data).hexdigest() != hashes[name]:
            raise ValueError(f"Lucide file changed: {name}")
        sources[name] = data
    return manifest, sources


def sprite(manifest: dict, sources: dict[str, bytes]) -> str:
    symbols = []
    for name, upstream in manifest["icons"].items():
        body = icon_body(sources[f"{upstream}.svg"])
        symbols.append(f'    <symbol id="i-{name}" viewBox="0 0 24 24">{body}</symbol>')
    return SPRITE_OPEN + "\n" + "\n".join(symbols) + "\n  " + SPRITE_CLOSE


def sprite_bounds(page: str) -> tuple[int, int]:
    if page.count(SPRITE_OPEN) != 1:
        raise ValueError("missing or duplicate inline sprite")
    start = page.index(SPRITE_OPEN)
    end = page.find(SPRITE_CLOSE, start)
    if end < 0:
        raise ValueError("incomplete inline sprite")
    return start, end + len(SPRITE_CLOSE)


def check_online(sources: dict[str, bytes]) -> None:
    for name, local in sources.items():
        path = name if name == "LICENSE" else f"icons/{name}"
        request = urllib.request.Request(
            f"https://raw.githubusercontent.com/lucide-icons/lucide/{COMMIT}/{path}",
            headers={"User-Agent": "acp-local-ide-source-audit"},
        )
        with urllib.request.urlopen(request, timeout=20) as response:
            remote = response.read(65537)
        if remote != local:
            raise ValueError(f"Lucide upstream does not match: {name}")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--snippet", action="store_true", help="print the verified generated sprite"
    )
    parser.add_argument(
        "--online",
        action="store_true",
        help="also compare files with the pinned upstream commit",
    )
    args = parser.parse_args()
    try:
        manifest, sources = load_sources()
        rendered = sprite(manifest, sources)
        if args.online:
            check_online(sources)
        if args.snippet:
            print(rendered)
            return 0
        page = read_regular(ROOT / "public" / "index.html").decode("utf-8")
        start, end = sprite_bounds(page)
        if page[start:end] != rendered:
            raise ValueError("inline sprite differs from pinned icon files")
        print(
            "Lucide sprite and notices match"
            + (" pinned upstream files." if args.online else " local pinned files.")
        )
        return 0
    except (
        OSError,
        UnicodeError,
        ValueError,
        ET.ParseError,
        json.JSONDecodeError,
    ) as error:
        print(f"Lucide check failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
