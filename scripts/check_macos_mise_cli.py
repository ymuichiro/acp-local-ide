#!/usr/bin/env python3
"""Check a real CLI version with a Finder-like path and an isolated Node fallback.

No user's CLI home, credentials, project, or model provider is used. The CLI
is restricted to a disposable directory and cannot make outbound connections.
"""

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

from probe_safety import node_root_for, open_private_log


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--copilot", required=True, type=Path)
    parser.add_argument("--node", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    if sys.platform != "darwin":
        parser.error("macOS is required")
    copilot = args.copilot.resolve(strict=True)
    node = args.node.resolve(strict=True)
    node_root = node_root_for(node)
    if not copilot.is_file() or not os.access(copilot, os.X_OK):
        raise RuntimeError("an executable Copilot CLI is required")

    with tempfile.TemporaryDirectory(
        prefix="acp-mise-path-", dir="/private/tmp"
    ) as temporary:
        parent = Path(temporary)
        task = parent / "task"
        home = task / "home"
        workspace = task / "workspace"
        installs = home / ".local/share/mise/installs/node"
        installs.mkdir(parents=True, mode=0o700)
        workspace.mkdir(mode=0o700)
        (home / ".local/bin").mkdir(parents=True, mode=0o700)
        (installs / "global").symlink_to(node_root, target_is_directory=True)
        fallback = (installs / "global/bin").resolve(strict=True)
        if (fallback / "node").resolve(strict=True) != node:
            raise RuntimeError(
                "the synthetic global link does not select the requested Node"
            )
        outside = parent / "outside.txt"
        outside.write_text("sandbox boundary", encoding="utf-8")
        policy = (
            "(version 1)(allow default)(deny network-outbound)"
            '(deny mach-lookup (global-name "com.apple.securityd"))'
            '(deny file-write* (require-all (require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (literal "/dev/null"))))'
            "(deny file-read-data (require-all "
            '(require-any (subpath "/Users")(subpath "/Volumes")'
            '(subpath "/private/var/folders")(subpath "/private/tmp")) '
            '(require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (literal (param "SAFE_PARENT"))) '
            '(require-not (literal "/private/tmp")) '
            '(require-not (subpath (param "NODE_ROOT")))))'
        )
        sandbox = [
            "/usr/bin/sandbox-exec",
            "-p",
            policy,
            "-D",
            f"TASK_TEMP={task}",
            "-D",
            f"SAFE_PARENT={parent}",
            "-D",
            f"NODE_ROOT={node_root}",
        ]
        paths = [
            "/usr/bin",
            "/bin",
            "/usr/sbin",
            "/sbin",
            "/opt/homebrew/bin",
            "/usr/local/bin",
            str(home / ".local/bin"),
        ]
        base_path = os.pathsep.join(paths)
        if shutil.which("node", path=base_path):
            raise RuntimeError(
                "the baseline already has Node; this is not a fallback test"
            )
        env = {
            "HOME": str(home),
            "PATH": base_path,
            "TMPDIR": str(task),
            "COPILOT_HOME": str(task / "cli"),
            "COPILOT_CACHE_HOME": str(task / "cache"),
            "XDG_CACHE_HOME": str(task / "cache"),
            "GH_PROMPT_DISABLED": "1",
            "GH_NO_UPDATE_NOTIFIER": "1",
            "LC_ALL": "C",
        }

        def run(command, environment):
            return subprocess.run(
                [*sandbox, *command],
                cwd=workspace,
                env=environment,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=30,
                check=False,
            )

        if run(["/bin/cat", str(outside)], env).returncode == 0:
            raise RuntimeError("sandbox did not reject a sibling file")
        before = run([str(copilot), "--version"], env)
        if before.returncode == 0 or b"node" not in before.stderr.lower():
            raise RuntimeError("baseline did not demonstrate the missing Node")
        after = run(
            [str(copilot), "--version"],
            {**env, "PATH": os.pathsep.join([base_path, str(fallback)])},
        )
        output_text = after.stdout.decode("utf-8", errors="strict").strip()
        version = re.search(
            r"(?m)^(?:GitHub Copilot CLI )?(\d+\.\d+\.\d+)\.?$", output_text
        )
        if after.returncode != 0 or not version or len(output_text) > 512:
            detail = after.stderr.decode("utf-8", errors="replace")[-1000:]
            detail = detail.replace(str(parent), "<test>").replace(
                str(node_root), "<node>"
            )
            raise RuntimeError(
                f"Copilot version failed with the global Node fallback ({after.returncode}; stdout={output_text[:200]!r}): {detail}"
            )
        report = {
            "result": "PASS",
            "scope": "real Copilot --version, synthetic home and workspace",
            "cli_version": version.group(1),
            "baseline_missing_node": True,
            "mise_global_fallback_succeeded": True,
            "sandbox_sibling_read_denied": True,
            "outbound_network": "denied",
            "model_requests": 0,
            "limitations": "not a Finder launch or an authenticated conversation",
        }
        with open_private_log(args.output) as output:
            json.dump(report, output, ensure_ascii=False, indent=2)
            output.write("\n")
        print(json.dumps(report, ensure_ascii=False))


if __name__ == "__main__":
    main()
