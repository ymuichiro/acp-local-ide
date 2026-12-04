"""Compile the shared app icon for the macOS bundle builders."""

import plistlib
import shutil
import subprocess
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
ICON_SOURCE = ROOT / "assets/macos/AppIcon.icon"
ICON_FILES = frozenset(
    {"Contents/Resources/AppIcon.icns", "Contents/Resources/Assets.car"}
)
ICON_INFO = {"CFBundleIconFile": "AppIcon", "CFBundleIconName": "AppIcon"}


def compile_app_icon(resources: Path) -> dict[str, str]:
    with tempfile.TemporaryDirectory(prefix="acp-app-icon-") as directory:
        output = Path(directory).resolve()
        partial_plist = output / "IconInfo.plist"
        result = subprocess.run(
            [
                "xcrun",
                "actool",
                "--compile",
                str(output),
                "--platform",
                "macosx",
                "--minimum-deployment-target",
                "11.0",
                "--app-icon",
                ICON_SOURCE.stem,
                "--output-partial-info-plist",
                str(partial_plist),
                str(ICON_SOURCE),
            ],
            capture_output=True,
            text=True,
        )
        if result.returncode:
            raise ValueError(
                "app icon compilation requires Xcode 26 or later selected by xcode-select"
                f"\n{result.stderr}{result.stdout}"
            )
        if plistlib.loads(partial_plist.read_bytes()) != ICON_INFO:
            raise ValueError("actool returned unexpected app icon metadata")
        for relative in sorted(ICON_FILES):
            name = Path(relative).name
            with (
                (output / name).open("rb") as source,
                (resources / name).open("xb") as target,
            ):
                shutil.copyfileobj(source, target)
    return ICON_INFO.copy()
