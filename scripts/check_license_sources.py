#!/usr/bin/env python3
"""Audit preview Cargo license sources; do not turn fallback text into notices."""

import argparse
import hashlib
import json
import os
import re
import stat
import subprocess
import sys
import tempfile
import tomllib
from pathlib import Path

EXPECTED_VERSION = "cargo-about 0.9.2"
MAX_REPORT = 32 * 1024 * 1024
REPOSITORY = Path(__file__).resolve().parents[1]
VENDORED_PATH = re.compile(rb'^path = "@repository/(third_party/[^"\r\n]+)"$', re.M)
PLACEHOLDER = re.compile(
    r"<\s*(?:year|copyright holders?)\s*>|\[\s*(?:year|copyright holders?)\s*\]",
    re.IGNORECASE,
)


def resolve_vendored_paths(config_bytes: bytes) -> bytes:
    def absolute_path(match: re.Match[bytes]) -> bytes:
        relative = Path(match[1].decode("utf-8"))
        source = (REPOSITORY / relative).resolve(strict=True)
        if not source.is_relative_to(REPOSITORY / "third_party"):
            raise ValueError("vendored license source is outside third_party")
        provenance = json.loads(source.with_name("provenance.json").read_bytes())
        lock = tomllib.loads(Path("Cargo.lock").read_text(encoding="utf-8"))
        packages = [
            package
            for package in lock["package"]
            if package["name"] == provenance["name"]
        ]
        if (
            len(packages) != 1
            or packages[0]["version"] != provenance["version"]
            or packages[0].get("checksum") != provenance["crate_sha256"]
            or source.name != provenance["file"]
            or hashlib.sha256(source.read_bytes()).hexdigest() != provenance["sha256"]
        ):
            raise ValueError(f"vendored license provenance requires review: {relative}")
        return b"path = " + json.dumps(str(source), ensure_ascii=False).encode("utf-8")

    return VENDORED_PATH.sub(absolute_path, config_bytes)


def load_report(tool: str, config: Path, offline: bool) -> dict:
    version = subprocess.run(
        [tool, "about", "--version"],
        capture_output=True,
        text=True,
        timeout=15,
        check=True,
    )
    if version.stdout.strip() != EXPECTED_VERSION:
        raise ValueError(f"expected {EXPECTED_VERSION}")
    with (
        tempfile.TemporaryDirectory(prefix="acp-license-config-") as directory,
        tempfile.TemporaryFile() as output,
    ):
        resolved_config = Path(directory) / "about.toml"
        resolved_config.write_bytes(resolve_vendored_paths(config.read_bytes()))
        command = [
            tool,
            "about",
            "generate",
            "--config",
            os.fspath(resolved_config),
            "--locked",
            "--fail",
            "--format",
            "json",
        ]
        if offline:
            command.append("--offline")
        result = subprocess.run(
            command, stdout=output, stderr=subprocess.PIPE, timeout=120
        )
        if result.returncode:
            raise ValueError(f"cargo-about failed with status {result.returncode}")
        if output.tell() > MAX_REPORT:
            raise ValueError("cargo-about report exceeds the size limit")
        output.seek(0)
        return json.load(output)


def local_source_matches(source: Path, expected: str) -> bool:
    try:
        fd = os.open(source, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
        with os.fdopen(fd, "rb") as source_file:
            before = os.fstat(source_file.fileno())
            if not stat.S_ISREG(before.st_mode) or before.st_size > 2 * 1024 * 1024:
                return False
            content = source_file.read(2 * 1024 * 1024 + 1).decode("utf-8")
            after = os.fstat(source_file.fileno())
            return (
                before.st_dev,
                before.st_ino,
                before.st_size,
                before.st_mtime_ns,
            ) == (
                after.st_dev,
                after.st_ino,
                after.st_size,
                after.st_mtime_ns,
            ) and " ".join(expected.split()) in " ".join(content.split())
    except (OSError, ValueError, UnicodeError):
        return False


def inspect(report: dict) -> list[str]:
    licenses = report.get("licenses")
    if not isinstance(licenses, list) or not licenses:
        raise ValueError("invalid or empty license report")
    crates = report.get("crates")
    if not isinstance(crates, list) or not crates:
        raise ValueError("invalid or empty dependency inventory")
    expected = set()
    for item in crates:
        package = item.get("package") if isinstance(item, dict) else None
        if not isinstance(package, dict) or not isinstance(package.get("id"), str):
            raise ValueError("invalid dependency identity")
        expected.add(package["id"])
    observed = set()
    issues = set()
    for item in licenses:
        if (
            not isinstance(item, dict)
            or not isinstance(item.get("text"), str)
            or not item["text"].strip()
            or not isinstance(item.get("id"), str)
            or not item["id"].strip()
        ):
            raise ValueError("invalid license entry")
        used = item.get("used_by")
        if not isinstance(used, list) or not used:
            raise ValueError("license has no associated package")
        source = item.get("source_path")
        for entry in used:
            package = entry.get("crate") if isinstance(entry, dict) else None
            if (
                not isinstance(package, dict)
                or not isinstance(package.get("name"), str)
                or not isinstance(package.get("version"), str)
                or not isinstance(package.get("id"), str)
            ):
                raise ValueError("invalid package entry")
            observed.add(package["id"])
            name = f"{package['name']} {package['version']}"
            if not isinstance(source, str) or not source:
                issues.add(f"{name}: no source file; generated fallback text")
            if (
                isinstance(source, str)
                and source
                and Path(source).is_absolute()
                and not local_source_matches(Path(source), item["text"])
            ):
                issues.add(f"{name}: local license source is unavailable or changed")
            if PLACEHOLDER.search(item["text"]):
                issues.add(f"{name}: license text contains an unresolved placeholder")
            # cargo-about reports both crate-local and repository-root sources
            # as relative paths. Prefer the actual published file when present;
            # otherwise a dirty VCS revision cannot establish the git source.
            if isinstance(source, str) and source and not Path(source).is_absolute():
                manifest = package.get("manifest_path")
                if not isinstance(manifest, str):
                    issues.add(f"{name}: source revision is unavailable")
                    continue
                try:
                    relative = Path(source)
                    if ".." in relative.parts:
                        issues.add(f"{name}: invalid relative license source")
                        continue
                    root = Path(manifest).parent.resolve(strict=True)
                    local_path = root / relative
                    try:
                        local_path.lstat()
                    except FileNotFoundError:
                        local_present = False
                    else:
                        local_present = True
                    if local_present:
                        if not local_path.parent.resolve(strict=True).is_relative_to(
                            root
                        ) or not local_source_matches(local_path, item["text"]):
                            issues.add(
                                f"{name}: local license source is unavailable or changed"
                            )
                        continue
                    vcs_path = root / ".cargo_vcs_info.json"
                    if vcs_path.stat().st_size > 8192:
                        raise ValueError("oversized VCS metadata")
                    vcs = json.loads(vcs_path.read_text(encoding="utf-8"))
                    git = vcs.get("git", {})
                    revision = git.get("sha1", "")
                    if not isinstance(revision, str) or not re.fullmatch(
                        r"[0-9a-f]{40}", revision
                    ):
                        issues.add(f"{name}: source revision is unavailable")
                    if git.get("dirty") is True:
                        issues.add(f"{name}: published source was marked dirty")
                except (OSError, ValueError, json.JSONDecodeError, AttributeError):
                    issues.add(f"{name}: source revision is unavailable")
    if expected != observed:
        raise ValueError("license entries do not cover the dependency inventory")
    return sorted(issues)


def render(report: dict, fingerprints: list[bytes]) -> str:
    lock_hash, manifest_hash, config_hash = (value.hex() for value in fingerprints)
    chunks = [
        "Third-party Cargo license inventory for a development preview\n",
        f"Generator: {EXPECTED_VERSION}\nCargo.lock SHA-256: {lock_hash}\nCargo.toml SHA-256: {manifest_hash}\nConfig SHA-256: {config_hash}\n",
        "This is a dependency inventory, not a complete distribution or legal review.\n",
        "The application's own license, non-Cargo assets, bundled SQLite, platform terms, and release artifacts require separate review.\n",
    ]
    for item in report["licenses"]:
        packages = sorted(
            {
                f"{entry['crate']['name']} {entry['crate']['version']}"
                for entry in item["used_by"]
            }
        )
        chunks.extend(
            [
                "\n",
                "=" * 72,
                "\n",
                item.get("id", "unknown"),
                "\n",
                ", ".join(packages),
                "\n\n",
                item["text"],
                "\n",
            ]
        )
    return "".join(chunks)


def render_partial(report: dict, issues: list[str], fingerprints: list[bytes]) -> str:
    """List only source-checked packages; explicitly omit every flagged one."""
    omitted_names = {issue.split(": ", 1)[0] for issue in issues}
    omitted_ids = {
        entry["package"]["id"]
        for entry in report["crates"]
        if f"{entry['package'].get('name')} {entry['package'].get('version')}"
        in omitted_names
    }
    if not omitted_ids:
        raise ValueError("unresolved issues cannot be associated with packages")
    safe_crates = [
        entry for entry in report["crates"] if entry["package"]["id"] not in omitted_ids
    ]
    safe_licenses = []
    for item in report["licenses"]:
        used = [
            entry
            for entry in item["used_by"]
            if entry["crate"]["id"] not in omitted_ids
        ]
        if used:
            safe_licenses.append({**item, "used_by": used})
    safe_report = {"crates": safe_crates, "licenses": safe_licenses}
    if not safe_crates or inspect(safe_report):
        raise ValueError("partial inventory still contains unresolved source checks")
    omitted_actual = {
        f"{entry['package']['name']} {entry['package']['version']}"
        for entry in report["crates"]
        if entry["package"]["id"] in omitted_ids
    }
    if omitted_actual != omitted_names:
        raise ValueError("unresolved issue list does not match omitted packages")
    header = (
        "INCOMPLETE THIRD-PARTY CARGO NOTICES - DEVELOPMENT PREVIEW ONLY\n"
        "This file omits unresolved packages and is not a complete distribution notice.\n"
        f"Source-checked packages: {len(safe_crates)}; omitted packages: {len(omitted_ids)}.\n"
        "Omitted packages and unresolved source checks:\n"
        + "".join(f"- {issue}\n" for issue in issues)
        + "\n"
    )
    return header + render(safe_report, fingerprints)


def publish(text: str, output: Path, inputs: list[Path], before: list[bytes]) -> None:
    # A completed file is published without replacing an existing
    # destination; a partial write never becomes the final notice.
    with tempfile.NamedTemporaryFile(
        mode="w",
        encoding="utf-8",
        dir=output.parent,
        prefix=".license-notice-",
        delete=False,
    ) as destination:
        temporary = Path(destination.name)
        try:
            destination.write(text)
            destination.flush()
            os.fsync(destination.fileno())
        except BaseException:
            temporary.unlink(missing_ok=True)
            raise
    try:
        if before != [hashlib.sha256(path.read_bytes()).digest() for path in inputs]:
            raise ValueError("license inputs changed before publication")
        os.link(temporary, output, follow_symlinks=False)
    finally:
        temporary.unlink(missing_ok=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--cargo-about", default="cargo-about")
    parser.add_argument("--config", type=Path, default=Path("docs/licenses-macos.toml"))
    parser.add_argument("--offline", action="store_true")
    outputs = parser.add_mutually_exclusive_group()
    outputs.add_argument(
        "--output",
        type=Path,
        help="create a new inventory only when all source checks pass",
    )
    outputs.add_argument(
        "--partial-output",
        type=Path,
        help="create an explicitly incomplete inventory of verified sources; exit 2 while unresolved",
    )
    args = parser.parse_args()
    try:
        inputs = [Path("Cargo.lock"), Path("Cargo.toml"), args.config]
        before = [hashlib.sha256(path.read_bytes()).digest() for path in inputs]
        report = load_report(args.cargo_about, args.config, args.offline)
        if before != [hashlib.sha256(path.read_bytes()).digest() for path in inputs]:
            raise ValueError("license inputs changed during generation")
        issues = inspect(report)
        if issues:
            print("License source review required:", file=sys.stderr)
            for issue in issues:
                print(f"- {issue}", file=sys.stderr)
            if args.partial_output:
                publish(
                    render_partial(report, issues, before),
                    args.partial_output,
                    inputs,
                    before,
                )
            return 2
        if args.partial_output:
            raise ValueError(
                "all sources passed; use --output for the complete inventory"
            )
        if args.output:
            publish(render(report, before), args.output, inputs, before)
        print(
            "License source checks passed; separate distribution review is still required."
        )
        return 0
    except (
        OSError,
        ValueError,
        KeyError,
        TypeError,
        json.JSONDecodeError,
        subprocess.SubprocessError,
    ) as error:
        print(f"License source check failed: {error}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
