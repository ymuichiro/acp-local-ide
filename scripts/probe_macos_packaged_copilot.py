#!/usr/bin/env python3
"""Exercise the packaged macOS app with real Copilot and a local fake provider.

The CLI is sandboxed, has isolated state and synthetic credentials, and can
reach only the local provider. The caller operates the new Chrome tab against
the printed temporary workspace; no real user files or model calls are used.
"""

import argparse
import hashlib
import json
import os
import re
import select
import shlex
import signal
import socket
import subprocess
import sys
import tempfile
from pathlib import Path

from probe_copilot_interactions import Recorder
from probe_copilot_tool_provider import SyntheticProvider
from probe_safety import node_root_for, open_private_log

ROOT = Path(__file__).resolve().parent.parent


def run_command(command, *, cwd, env, timeout=15):
    return subprocess.run(
        command,
        cwd=cwd,
        env=env,
        stdin=subprocess.DEVNULL,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        timeout=timeout,
    )


def run(app, copilot, node, output, provider_model, second_session):
    if sys.platform != "darwin":
        raise RuntimeError("this probe requires macOS")
    app = app.resolve(strict=True)
    copilot = copilot.resolve(strict=True)
    node = node.resolve(strict=True)
    node_root = node_root_for(node)
    if (
        not app.is_relative_to((ROOT / "target").resolve())
        or not app.is_file()
        or not os.access(app, os.X_OK)
        or not copilot.is_file()
        or not os.access(copilot, os.X_OK)
    ):
        raise RuntimeError(
            "a local candidate and installed Copilot executable are required"
        )

    with (
        open_private_log(output) as stream,
        tempfile.TemporaryDirectory(
            prefix="acp-packaged-copilot-", dir="/private/tmp"
        ) as temporary,
    ):
        parent = Path(temporary)
        task = parent / "task"
        task.mkdir(mode=0o700)
        for name in ("bin", "workspace", "workspace-two", "cli", "cache"):
            (task / name).mkdir(mode=0o700)
        workspace = task / "workspace"
        (workspace / "synthetic-edit.txt").write_text("before\n", encoding="utf-8")
        forbidden = parent / "outside-synthetic.txt"
        forbidden.write_text("synthetic boundary\n", encoding="utf-8")
        git_env = {
            "PATH": "/usr/bin:/bin",
            "GIT_CONFIG_GLOBAL": "/dev/null",
            "GIT_CONFIG_NOSYSTEM": "1",
            "GIT_TERMINAL_PROMPT": "0",
            "LC_ALL": "C",
        }
        found = run_command(
            ["/usr/bin/xcrun", "--find", "git"], cwd=workspace, env=git_env
        )
        git = Path(found.stdout.decode("utf-8").strip())
        if found.returncode != 0 or not git.is_absolute() or not git.is_file():
            raise RuntimeError("Git unavailable")
        for args in (
            ["-c", "init.defaultBranch=main", "init", "-q", "--template="],
            ["add", "synthetic-edit.txt"],
            [
                "-c",
                "user.name=Synthetic Test",
                "-c",
                "user.email=synthetic@example.invalid",
                "commit",
                "-q",
                "-m",
                "Synthetic fixture",
            ],
        ):
            result = run_command(
                [str(git), "-c", "core.hooksPath=/dev/null", *args],
                cwd=workspace,
                env=git_env,
            )
            if result.returncode != 0:
                raise RuntimeError("synthetic Git setup failed")

        # Seed a working-tree change for the Git diff viewer.
        (workspace / "synthetic-edit.txt").write_text("after\n", encoding="utf-8")
        recorder = Recorder(stream)
        with SyntheticProvider(
            recorder.record, tool_call=True, second_session=second_session
        ) as provider:
            port = provider.server.server_address[1]
            policy = (
                "(version 1)(allow default)"
                "(deny network-outbound)"
                f'(allow network-outbound (remote ip "localhost:{port}"))'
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
            boundary = run_command(
                [*sandbox, "/bin/cat", str(forbidden)], cwd=workspace, env=git_env
            )
            if boundary.returncode == 0:
                raise RuntimeError("sandbox did not reject a sibling file")
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as decoy:
                decoy.bind(("127.0.0.1", 0))
                decoy.listen(1)
                direct = run_command(
                    [
                        "/usr/bin/nc",
                        "-z",
                        "-w",
                        "2",
                        "127.0.0.1",
                        str(decoy.getsockname()[1]),
                    ],
                    cwd=workspace,
                    env=git_env,
                )
                if direct.returncode != 0:
                    raise RuntimeError("loopback boundary test was unavailable")
                check = run_command(
                    [
                        *sandbox,
                        "/usr/bin/nc",
                        "-z",
                        "-w",
                        "2",
                        "127.0.0.1",
                        str(decoy.getsockname()[1]),
                    ],
                    cwd=workspace,
                    env=git_env,
                )
                if check.returncode == 0:
                    raise RuntimeError(
                        "sandbox did not reject an unrelated loopback port"
                    )
            version_env = {
                **git_env,
                "PATH": os.pathsep.join([str(node.parent), "/usr/bin", "/bin"]),
                "COPILOT_HOME": str(task / "cli"),
                "COPILOT_CACHE_HOME": str(task / "cache"),
            }
            version = run_command(
                [*sandbox, str(copilot), "--version"], cwd=workspace, env=version_env
            )
            version_text = version.stdout.decode("utf-8", errors="replace").strip()
            version_match = re.search(
                r"(?m)^(?:GitHub Copilot CLI )?([0-9]+\.[0-9]+\.[0-9]+)\.?$",
                version_text,
            )
            if version.returncode != 0 or len(version_text) > 512 or not version_match:
                detail = version.stderr.decode("utf-8", errors="replace")[
                    -1200:
                ].replace(str(task), "<test>")
                raise RuntimeError(
                    f"sandboxed Copilot version could not be confirmed ({version.returncode}; stdout={version_text[:100]!r}): {detail}"
                )

            wrapper = task / "bin/copilot"
            command = [*sandbox, str(copilot)]
            wrapper.write_text(
                "#!/bin/sh\nexec "
                + " ".join(shlex.quote(part) for part in command)
                + ' "$@"\n',
                encoding="utf-8",
            )
            wrapper.chmod(0o700)
            environment = {
                **git_env,
                "PATH": os.pathsep.join(
                    [str(task / "bin"), str(node.parent), "/usr/bin", "/bin"]
                ),
                "TMPDIR": str(task),
                "COPILOT_HOME": str(task / "cli"),
                "COPILOT_CACHE_HOME": str(task / "cache"),
                "XDG_CACHE_HOME": str(task / "cache"),
                "GH_PROMPT_DISABLED": "1",
                "GH_NO_UPDATE_NOTIFIER": "1",
                "NO_PROXY": "127.0.0.1,localhost",
                "no_proxy": "127.0.0.1,localhost",
                "COPILOT_PROVIDER_TYPE": "openai",
                "COPILOT_PROVIDER_WIRE_API": "responses",
                "COPILOT_PROVIDER_API_KEY": provider.key,
                "OPENAI_API_KEY": provider.key,
                "COPILOT_PROVIDER_BASE_URL": provider.base_url,
            }
            if provider_model:
                environment["COPILOT_MODEL"] = "gpt-6-luna"
            recorder.record(
                event="probe_start",
                cli_version=version_match.group(1),
                app_sha256=hashlib.sha256(app.read_bytes()).hexdigest(),
                sandbox_sibling_read_denied=True,
                sandbox_other_port_denied=True,
                external_model_requests=0,
                provider="synthetic_loopback",
                provider_model_environment=provider_model,
                second_session=second_session,
            )
            process = subprocess.Popen(
                [str(app), "--data-dir", str(task / "data")],
                cwd=workspace,
                env=environment,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            print(
                json.dumps(
                    {
                        "stage": "browser_ready",
                        "workspace": str(workspace),
                        "workspace_two": str(task / "workspace-two"),
                        "app_pid": process.pid,
                    }
                ),
                flush=True,
            )
            observed = False
            marker = False
            second_marker = False
            fixture_preserved = False
            try:
                for _ in range(20):
                    ready, _, _ = select.select([sys.stdin], [], [], 30)
                    if ready:
                        observed = sys.stdin.readline().strip() == "observed-success"
                        break
                marker_path = workspace / "acp_interaction_marker.txt"
                marker = (
                    marker_path.is_file()
                    and marker_path.read_text(encoding="utf-8") == "acp_probe"
                )
                second_marker_path = task / "workspace-two/acp_interaction_marker.txt"
                second_marker = (
                    second_marker_path.is_file()
                    and second_marker_path.read_text(encoding="utf-8") == "acp_probe"
                )
                fixture_preserved = (workspace / "synthetic-edit.txt").read_text(
                    encoding="utf-8"
                ) == "after\n"
            finally:
                if process.poll() is None:
                    process.send_signal(signal.SIGTERM)
                    try:
                        process.wait(timeout=15)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)
                clean = (
                    process.returncode == 0
                    and not (task / "data/instance.lock").exists()
                )
                recorder.record(
                    event="probe_result",
                    ui_observed=observed,
                    marker_created=marker,
                    second_marker_created=second_marker,
                    fixture_preserved=fixture_preserved,
                    synthetic_provider_requests=provider.requests,
                    external_model_requests=0,
                    app_stopped_cleanly=clean,
                )
            expected_requests = 4 if second_session else 2
            success = (
                observed
                and marker
                and (not second_session or second_marker)
                and fixture_preserved
                and provider.requests == expected_requests
                and clean
            )
            print(
                json.dumps(
                    {
                        "stage": "complete",
                        "success": success,
                        "marker_created": marker,
                        "second_marker_created": second_marker,
                        "fixture_preserved": fixture_preserved,
                        "provider_requests": provider.requests,
                        "clean": clean,
                    }
                ),
                flush=True,
            )
            if not success:
                raise RuntimeError("packaged Copilot workflow was incomplete")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", required=True, type=Path)
    parser.add_argument("--copilot", required=True, type=Path)
    parser.add_argument("--node", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    parser.add_argument(
        "--provider-model",
        action="store_true",
        help="set a synthetic BYOK default model in the isolated CLI environment",
    )
    parser.add_argument(
        "--second-session",
        action="store_true",
        help="allow two bounded fixed-tool turns and check markers in both workspaces",
    )
    args = parser.parse_args()
    run(
        args.app,
        args.copilot,
        args.node,
        args.output,
        args.provider_model,
        args.second_session,
    )


if __name__ == "__main__":
    main()
