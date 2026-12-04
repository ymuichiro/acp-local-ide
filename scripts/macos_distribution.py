#!/usr/bin/env python3
"""Prepare and finish a Developer ID distribution; never upload an app."""

import argparse
import hashlib
import json
import os
import plistlib
import re
import shlex
import subprocess
import sys
import tempfile
import uuid
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
STATE = "distribution-state.json"
SUBMISSION = "notary-submission.zip"
FINAL = "acp-local-ide-macos.zip"
README = ROOT / "docs/MACOS_DISTRIBUTION_README.ja.txt"


def run(
    command: list[str], *, capture: bool = False, cwd: Path | None = None
) -> subprocess.CompletedProcess:
    return subprocess.run(
        command, check=True, text=True, capture_output=capture, cwd=cwd
    )


def run_private(command: list[str], failure: str) -> subprocess.CompletedProcess:
    # Apple tools can include the certificate subject and the full command in
    # diagnostics. Keep both streams and subprocess exceptions out of CI logs.
    try:
        return run(command, capture=True)
    except (OSError, subprocess.CalledProcessError):
        raise ValueError(failure) from None


def assess_gatekeeper(app: Path) -> None:
    run_private(
        ["/usr/sbin/spctl", "--assess", "--type", "execute", "--verbose=2", str(app)],
        "Gatekeeper assessment failed",
    )


def validate_ticket(app: Path) -> None:
    run_private(
        ["/usr/bin/xcrun", "stapler", "validate", str(app)],
        "notarization ticket validation failed",
    )


def digest(path: Path) -> str:
    value = hashlib.sha256()
    with path.open("rb") as source:
        while data := source.read(1024 * 1024):
            value.update(data)
    return value.hexdigest()


def candidate_details(app: Path) -> dict:
    if app.suffix != ".app" or app.is_symlink() or not app.is_dir():
        raise ValueError("candidate must be a real .app directory")
    with (app / "Contents/Info.plist").open("rb") as source:
        info = plistlib.load(source)
    if not isinstance(info, dict) or info.get("CFBundlePackageType") != "APPL":
        raise ValueError("candidate is not an application bundle")
    identifier = info.get("CFBundleIdentifier")
    version = info.get("CFBundleShortVersionString")
    executable = info.get("CFBundleExecutable")
    if not all(
        isinstance(value, str) and value for value in (identifier, version, executable)
    ):
        raise ValueError("candidate needs a bundle identifier, version, and executable")
    binary = app / "Contents/MacOS" / executable
    if (
        "preview" in identifier.lower()
        or Path(executable).name != executable
        or not binary.is_file()
        or binary.is_symlink()
    ):
        raise ValueError(
            "candidate still identifies itself as a preview or has an invalid executable"
        )
    resources = app / "Contents/Resources"
    if (resources / "PREVIEW-README.txt").exists() or (
        resources / "THIRD-PARTY-CARGO-PARTIAL.txt"
    ).exists():
        raise ValueError("a development preview cannot be packaged as a release")
    for name in ("LICENSE", "LICENSE-LUCIDE", "THIRD-PARTY-CARGO.txt"):
        if not (resources / name).is_file() or (resources / name).is_symlink():
            raise ValueError(f"candidate is missing a regular {name}")
    return {"identifier": identifier, "version": version}


def installation_readme(app: Path) -> bytes:
    info = plistlib.loads((app / "Contents/Info.plist").read_bytes())
    executable = info["CFBundleExecutable"]
    launcher = shlex.quote(f"Applications/{app.name}/Contents/MacOS/{executable}")
    readme = README.read_bytes()
    if readme.count(b"@LAUNCHER@") != 1:
        raise ValueError("installation instructions need one launcher placeholder")
    return readme.replace(b"@LAUNCHER@", f'"$HOME"/{launcher}'.encode())


def complete_cargo_notice(cargo_about: str) -> bytes:
    """Generate the source-verified inventory for the macOS target."""
    with tempfile.TemporaryDirectory(prefix="acp-release-notices-") as temporary:
        inventory = Path(temporary) / "THIRD-PARTY-CARGO.txt"
        run(
            [
                sys.executable,
                str(ROOT / "scripts/check_license_sources.py"),
                "--cargo-about",
                cargo_about,
                "--config",
                str(ROOT / "docs/licenses-macos.toml"),
                "--output",
                str(inventory),
            ],
            cwd=ROOT,
        )
        return inventory.read_bytes()


def check_notices(app: Path, cargo_about: str) -> bytes:
    inventory = complete_cargo_notice(cargo_about)
    if inventory != (app / "Contents/Resources/THIRD-PARTY-CARGO.txt").read_bytes():
        raise ValueError(
            "candidate Cargo notices differ from the regenerated inventory"
        )
    if (app / "Contents/Resources/LICENSE").read_bytes() != (
        ROOT / "LICENSE"
    ).read_bytes():
        raise ValueError("candidate app license differs from this checkout")
    if (app / "Contents/Resources/LICENSE-LUCIDE").read_bytes() != (
        ROOT / "third_party/lucide/LICENSE"
    ).read_bytes():
        raise ValueError("candidate Lucide notice differs from this checkout")
    return inventory


def signature(app: Path, team_id: str | None = None) -> str:
    run_private(
        [
            "/usr/bin/codesign",
            "--verify",
            "--deep",
            "--strict",
            "--verbose=2",
            str(app),
        ],
        "code signature verification failed",
    )
    result = run_private(
        ["/usr/bin/codesign", "--display", "--verbose=4", str(app)],
        "code signature inspection failed",
    )
    details = result.stdout + result.stderr
    match = re.search(r"(?m)^CDHash=([0-9a-fA-F]+)$", details)
    if (
        not match
        or "Authority=Developer ID Application:" not in details
        or not re.search(r"(?m)^Timestamp=", details)
        or not re.search(r"flags=.*\bruntime\b", details)
    ):
        raise ValueError(
            "expected a timestamped Developer ID Application signature with hardened runtime"
        )
    if team_id and not re.search(
        rf"(?m)^TeamIdentifier={re.escape(team_id)}$", details
    ):
        raise ValueError("application signature uses a different Developer ID team")
    return match.group(1).lower()


def write_new(path: Path, text: str) -> None:
    with path.open("x", encoding="utf-8") as output:
        output.write(text)
        output.flush()
        os.fsync(output.fileno())


def prepare(
    app: Path,
    identity: str,
    directory: Path,
    cargo_about: str,
    *,
    keychain: Path | None = None,
    team_id: str | None = None,
) -> None:
    app = app.absolute()
    directory = directory.absolute()
    info = candidate_details(app)
    if not identity or identity == "-":
        raise ValueError("a Developer ID Application signing identity is required")
    parent = directory.parent.resolve(strict=True)
    if (
        not parent.is_dir()
        or parent == app.resolve()
        or app.resolve() in parent.parents
    ):
        raise ValueError("output directory must be outside the application")
    check_notices(app, cargo_about)
    directory.mkdir()
    signed = directory / app.name
    run(["/usr/bin/ditto", str(app), str(signed)])
    # Include installation instructions inside the signed bundle.
    instructions = signed / "Contents/Resources/CANDIDATE-README.txt"
    if instructions.is_symlink() or not instructions.is_file():
        raise ValueError("candidate is missing regular installation instructions")
    instructions.write_bytes(installation_readme(signed))
    signing_keychain = ["--keychain", str(keychain)] if keychain else []
    run_private(
        [
            "/usr/bin/codesign",
            "--force",
            "--options",
            "runtime",
            "--timestamp",
            "--sign",
            identity,
            *signing_keychain,
            str(signed),
        ],
        "Developer ID signing failed",
    )
    code_hash = signature(signed, team_id)
    archive = directory / SUBMISSION
    run(["/usr/bin/ditto", "-c", "-k", "--keepParent", str(signed), str(archive)])
    state = {
        **info,
        "app": app.name,
        "cdhash": code_hash,
        "submission_sha256": digest(archive),
    }
    write_new(directory / STATE, json.dumps(state, indent=2) + "\n")
    print(f"Signed candidate: {signed}")
    print(f"Notary submission ZIP: {archive}")
    print("Submit the ZIP with xcrun notarytool and keep the resulting submission ID.")


def finalize(
    directory: Path,
    submission_id: str,
    profile: str,
    *,
    keychain: Path | None = None,
    reject_notary_issues: bool = False,
) -> None:
    directory = directory.absolute()
    submission_id = str(uuid.UUID(submission_id))
    if not profile:
        raise ValueError("a notarytool keychain profile is required")
    notary_keychain = ["--keychain", str(keychain)] if keychain else []
    state = json.loads((directory / STATE).read_text(encoding="utf-8"))
    app_name = state.get("app")
    if not isinstance(app_name, str) or Path(app_name).name != app_name:
        raise ValueError("invalid prepared application name")
    app = directory / app_name
    info = candidate_details(app)
    if info != {key: state.get(key) for key in ("identifier", "version")}:
        raise ValueError("candidate identity changed after preparation")
    if digest(directory / SUBMISSION) != state.get("submission_sha256") or signature(
        app
    ) != state.get("cdhash"):
        raise ValueError("candidate or notary ZIP changed after preparation")
    archive = directory / FINAL
    if archive.exists() or archive.is_symlink():
        raise ValueError("distribution ZIP already exists")
    result = run_private(
        [
            "/usr/bin/xcrun",
            "notarytool",
            "info",
            submission_id,
            "--keychain-profile",
            profile,
            *notary_keychain,
            "--output-format",
            "json",
        ],
        "Apple notarization status could not be retrieved",
    )
    response = json.loads(result.stdout)
    if (
        response.get("status") != "Accepted"
        or str(response.get("id", "")).lower() != submission_id
        or response.get("name") != SUBMISSION
    ):
        raise ValueError(
            "the specified submission is not an accepted submission of this ZIP name"
        )
    log = run_private(
        [
            "/usr/bin/xcrun",
            "notarytool",
            "log",
            submission_id,
            "--keychain-profile",
            profile,
            *notary_keychain,
        ],
        "Apple notarization log could not be retrieved",
    ).stdout
    log_data = json.loads(log)
    if (
        str(log_data.get("jobId", "")).lower() != submission_id
        or log_data.get("status") != "Accepted"
    ):
        raise ValueError("notary log does not match the accepted submission")
    if str(log_data.get("sha256", "")).lower() != state.get("submission_sha256"):
        raise ValueError("notary log does not match the prepared ZIP hash")
    ticket = log_data.get("ticketContents")
    if not isinstance(ticket, list) or not any(
        isinstance(item, dict)
        and str(item.get("cdhash", "")).lower() == state.get("cdhash")
        for item in ticket
    ):
        raise ValueError(
            "notary log does not contain the prepared application's code hash"
        )
    # The operator must review warnings in this log before distribution.
    log_path = directory / "notary-log.json"
    if log_path.exists():
        if log_path.is_symlink() or log_path.read_text(encoding="utf-8") != log:
            raise ValueError("existing notary log differs from the returned log")
    else:
        write_new(log_path, log)
    if reject_notary_issues and log_data.get("issues") not in (None, []):
        raise ValueError(
            "notary log has issues; review it before preparing distribution"
        )
    run_private(
        ["/usr/bin/xcrun", "stapler", "staple", str(app)],
        "notarization ticket could not be attached",
    )
    validate_ticket(app)
    if signature(app) != state.get("cdhash"):
        raise ValueError("signature changed after stapling")
    assess_gatekeeper(app)
    run(["/usr/bin/ditto", "-c", "-k", "--keepParent", str(app), str(archive)])
    with zipfile.ZipFile(archive, "a") as distribution:
        distribution.writestr("README.txt", installation_readme(app))
    write_new(directory / "SHA256SUMS.txt", f"{digest(archive)}  {FINAL}\n")
    print(
        f"Prepared {archive}; review notary-log.json and test the downloaded distribution before release."
    )


def verify_distribution(directory: Path, version: str, team_id: str) -> None:
    archive = directory / FINAL
    checksum = (directory / "SHA256SUMS.txt").read_text(encoding="utf-8")
    if checksum != f"{digest(archive)}  {FINAL}\n":
        raise ValueError("distribution ZIP checksum differs")
    # Verify the stapled, redistributed bytes after extraction by a macOS tool.
    with tempfile.TemporaryDirectory(prefix="acp-verify-distribution-") as temporary:
        destination = Path(temporary)
        run(["/usr/bin/ditto", "-x", "-k", str(archive), str(destination)])
        apps = list(destination.glob("*.app"))
        if len(apps) != 1 or candidate_details(apps[0]) != {
            "identifier": "com.ymuichiro.acplocalide",
            "version": version,
        }:
            raise ValueError(
                "distribution does not contain the requested application version"
            )
        app = apps[0]
        if (destination / "README.txt").read_bytes() != installation_readme(app):
            raise ValueError("distribution instructions differ from this checkout")
        signature(app, team_id)
        validate_ticket(app)
        assess_gatekeeper(app)
    print(f"Verified the extracted Developer ID distribution for version {version}.")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    stages = parser.add_subparsers(dest="stage", required=True)
    sign = stages.add_parser(
        "prepare", help="sign a complete candidate and create the notary submission ZIP"
    )
    sign.add_argument("--app", type=Path, required=True)
    sign.add_argument("--identity", required=True)
    sign.add_argument("--output-directory", type=Path, required=True)
    sign.add_argument("--cargo-about", default="cargo-about")
    sign.add_argument("--keychain", type=Path)
    sign.add_argument("--team-id")
    finish = stages.add_parser(
        "finalize",
        help="verify an accepted submission, staple it, and create the distribution ZIP",
    )
    finish.add_argument("--directory", type=Path, required=True)
    finish.add_argument("--submission-id", required=True)
    finish.add_argument("--keychain-profile", required=True)
    finish.add_argument("--keychain", type=Path)
    finish.add_argument("--reject-notary-issues", action="store_true")
    verify = stages.add_parser("verify", help="verify the extracted distribution ZIP")
    verify.add_argument("--directory", type=Path, required=True)
    verify.add_argument("--version", required=True)
    verify.add_argument("--team-id", required=True)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("macOS distribution requires macOS")
    try:
        if args.stage == "prepare":
            prepare(
                args.app,
                args.identity,
                args.output_directory,
                args.cargo_about,
                keychain=args.keychain,
                team_id=args.team_id,
            )
        elif args.stage == "finalize":
            finalize(
                args.directory,
                args.submission_id,
                args.keychain_profile,
                keychain=args.keychain,
                reject_notary_issues=args.reject_notary_issues,
            )
        else:
            verify_distribution(args.directory, args.version, args.team_id)
    except (
        OSError,
        ValueError,
        KeyError,
        subprocess.CalledProcessError,
        json.JSONDecodeError,
        plistlib.InvalidFileException,
        zipfile.BadZipFile,
    ) as error:
        print(f"Distribution step did not complete: {error}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
