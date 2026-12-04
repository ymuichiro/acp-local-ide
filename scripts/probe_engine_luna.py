#!/usr/bin/env python3
"""One opt-in, sandboxed Copilot BYOK probe with backup and session restore.

The log contains fixed stage names, model ID and HTTP status only. It never
records prompts, responses, environment values, paths, credentials or IDs.
The optional follow-up sends one additional model request after restoration.
The optional synthetic provider sends no requests to an external model.
Gateway events are logged live; engine stages are collected after process exit,
so their sequence numbers do not establish ordering across those categories.
"""

import argparse
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
from pathlib import Path
from urllib.parse import urlparse

import probe_openai_gate as gate_module
from probe_copilot_interactions import Recorder
from probe_copilot_tool_provider import SyntheticProvider
from probe_safety import node_root_for, open_private_log


def run(binary, output, follow_up=False, synthetic=False):
    if sys.platform != "darwin":
        raise RuntimeError("macOS is required")
    root = Path(__file__).resolve().parent.parent
    binary = binary.resolve(strict=True)
    if not binary.is_relative_to((root / "target" / "debug" / "deps").resolve()):
        raise RuntimeError("test binary must be in this checkout's target directory")
    node = shutil.which("node")
    copilot = shutil.which("copilot")
    if not node or not copilot:
        raise RuntimeError("Copilot and Node are required")
    node_root = node_root_for(node)
    key = None
    if not synthetic:
        key = os.environ.get("COPILOT_PROVIDER_API_KEY")
        if (
            not key
            or key != os.environ.get("OPENAI_API_KEY")
            or os.environ.get("COPILOT_PROVIDER_TYPE", "").lower() != "openai"
            or urlparse(os.environ.get("COPILOT_PROVIDER_BASE_URL", "")).hostname
            != "api.openai.com"
        ):
            raise RuntimeError("the configured official OpenAI provider is unavailable")
    recorder = Recorder(output)
    request_limit = 2 if follow_up else 1
    recorder.record(
        event="probe_start",
        requested_model="gpt-6-luna",
        model_request_limit=request_limit,
        output_tokens_cap=None if synthetic else gate_module.MAX_OUTPUT,
        synthetic_fixed_response=synthetic,
        existing_github_cli_auth_allowed=False,
        provider="synthetic" if synthetic else "openai",
        external_model_requests_permitted=0 if synthetic else request_limit,
        output="structural_metadata_only",
    )
    gate_module.MAX_MODEL_REQUESTS = request_limit
    with tempfile.TemporaryDirectory(
        prefix="acp-engine-luna-", dir="/private/tmp"
    ) as temp:
        directory = Path(temp).resolve()
        for name in ("workspace", "home", "cache", "cli"):
            (directory / name).mkdir()
        project = directory / "workspace" / "project"
        project.mkdir()
        env = {
            name: os.environ[name] for name in ("LANG", "LC_ALL") if name in os.environ
        }
        env.update(
            {
                "HOME": str(directory / "home"),
                "TMPDIR": str(directory),
                "COPILOT_HOME": str(directory / "cli"),
                "COPILOT_CACHE_HOME": str(directory / "cache"),
                "XDG_CACHE_HOME": str(directory / "cache"),
                "GH_PROMPT_DISABLED": "1",
                "GH_NO_UPDATE_NOTIFIER": "1",
                "ACP_LOCAL_IDE_LUNA_PROBE": "1",
                "NO_PROXY": "127.0.0.1,localhost",
                "no_proxy": "127.0.0.1,localhost",
                "PATH": os.pathsep.join(
                    [str(node_root / "bin"), "/opt/homebrew/bin", "/usr/bin", "/bin"]
                ),
            }
        )
        if follow_up:
            env["ACP_LOCAL_IDE_LUNA_FOLLOW_UP"] = "1"
        if synthetic:
            env["ACP_LOCAL_IDE_LUNA_SYNTHETIC"] = "1"
        found = subprocess.run(
            ["/usr/bin/xcrun", "--find", "git"],
            cwd=directory / "workspace",
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=True,
        )
        git_path = Path(found.stdout.decode("utf-8").strip())
        if not git_path.is_absolute() or not git_path.is_file():
            raise RuntimeError("Git executable unavailable")
        env["PATH"] = os.pathsep.join([str(git_path.parent), env["PATH"]])
        git_env = {
            key: value
            for key, value in env.items()
            if not key.startswith("COPILOT_PROVIDER_") and key != "OPENAI_API_KEY"
        }
        git_env.update(
            {"LC_ALL": "C", "GIT_OPTIONAL_LOCKS": "0", "GIT_TERMINAL_PROMPT": "0"}
        )
        init = subprocess.run(
            [
                str(git_path),
                "-c",
                "init.defaultBranch=main",
                "-c",
                "core.hooksPath=/dev/null",
                "init",
                "-q",
                "--template=",
            ],
            cwd=project,
            env=git_env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.PIPE,
            timeout=10,
        )
        if init.returncode:
            recorder.record(event="temporary_git_init", status=init.returncode)
            recorder.record(
                event="probe_end", success=False, reason="temporary_git_init"
            )
            return False
        env["ACP_LOCAL_IDE_LUNA_WORKSPACE"] = str(project)
        rejected = []

        def record_gate(**values):
            if values.get("event") == "openai_model_request_rejected":
                rejected.append(True)
            recorder.record(**values)

        context_checks = []

        def observe_synthetic(body, ordinal):
            if ordinal == 2:
                encoded = json.dumps(body, ensure_ascii=True, separators=(",", ":"))
                checks = {
                    "prior_prompt_present": "BIRCH-42" in encoded,
                    "prior_assistant_present": "SYNTHETIC_DONE" in encoded,
                    "follow_up_present": "Repeat your previous assistant reply exactly."
                    in encoded,
                }
                context_checks.append(checks)
                recorder.record(event="synthetic_follow_up_context", **checks)

        gate_context = (
            SyntheticProvider(
                record_gate,
                text_only=True,
                text_turns=request_limit,
                observe_request=observe_synthetic,
            )
            if synthetic
            else gate_module.ModelGate(
                "gpt-6-luna",
                key,
                record_gate,
                max_requests=request_limit,
                isolate_client_key=True,
            )
        )
        with gate_context as gate:
            gate_key = gate.key if synthetic else gate.client_key
            port = gate.server.server_address[1]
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
                '(require-not (literal "/private/tmp")) '
                '(require-not (subpath (param "TASK_TEMP"))) '
                '(require-not (subpath (param "NODE_ROOT"))) '
                '(require-not (literal (param "TEST_BINARY")))))'
            )
            env["COPILOT_PROVIDER_TYPE"] = "openai"
            env["COPILOT_PROVIDER_WIRE_API"] = "responses"
            env["COPILOT_PROVIDER_API_KEY"] = gate_key
            env["OPENAI_API_KEY"] = gate_key
            env["COPILOT_PROVIDER_BASE_URL"] = gate.base_url
            sandbox = [
                "/usr/bin/sandbox-exec",
                "-p",
                policy,
                "-D",
                f"TASK_TEMP={directory}",
                "-D",
                f"NODE_ROOT={node_root}",
                "-D",
                f"TEST_BINARY={binary}",
            ]
            command = sandbox + [
                str(binary),
                "--ignored",
                "--exact",
                "engine::tests::real_copilot_luna_model_via_engine",
                "--nocapture",
            ]
            with tempfile.NamedTemporaryFile(
                prefix="acp-probe-boundary-", dir="/private/tmp"
            ) as outside:
                outside.write(b"synthetic boundary")
                outside.flush()
                direct = subprocess.run(
                    ["/bin/cat", outside.name],
                    cwd=project,
                    env=git_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=5,
                )
                denied = subprocess.run(
                    sandbox + ["/bin/cat", outside.name],
                    cwd=project,
                    env=git_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=5,
                )
                file_denied = direct.returncode == 0 and denied.returncode != 0
            with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as decoy:
                decoy.bind(("127.0.0.1", 0))
                decoy.listen(2)
                decoy.settimeout(5)
                check = [
                    "/usr/bin/nc",
                    "-z",
                    "-w",
                    "2",
                    "127.0.0.1",
                    str(decoy.getsockname()[1]),
                ]
                direct = subprocess.run(
                    check,
                    cwd=project,
                    env=git_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=5,
                )
                if direct.returncode == 0:
                    connection, _ = decoy.accept()
                    connection.close()
                denied = subprocess.run(
                    sandbox + check,
                    cwd=project,
                    env=git_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=5,
                )
                network_denied = direct.returncode == 0 and denied.returncode != 0
            recorder.record(
                event="sandbox_boundary_preflight",
                sibling_file_denied=file_denied,
                unrelated_loopback_denied=network_denied,
            )
            if not file_denied or not network_denied:
                recorder.record(
                    event="probe_end",
                    success=False,
                    reason="sandbox_boundary_preflight",
                )
                return False
            git_command = sandbox + [
                str(git_path),
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=/dev/null",
                "rev-parse",
                "--show-toplevel",
            ]
            git = subprocess.run(
                git_command,
                cwd=project,
                env=git_env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                timeout=10,
            )
            error = git.stderr.decode("utf-8", "replace").lower()
            recorder.record(
                event="sandbox_git_preflight",
                status=git.returncode,
                not_repository="not a git repository" in error,
                xcode="xcode" in error or "xcrun" in error,
                denied="not permitted" in error or "permission denied" in error,
                mentions_temporary_directory=str(directory).lower() in error,
                mentions_temporary_home=str(directory / "home").lower() in error,
                mentions_dev_null="/dev/null" in error,
                mentions_system_config="/etc/" in error,
                cwd_error="current working directory" in error,
                categories=[
                    name
                    for name, value in [
                        ("cannot_stat", "stat"),
                        ("cannot_access", "access"),
                        ("cannot_read", "read"),
                        ("cannot_open", "open"),
                        ("git_config", "config"),
                        ("ownership", "ownership"),
                        ("repository", "repository"),
                        ("working_tree", "work tree"),
                        ("cannot_change", "change to"),
                        ("path", "path"),
                    ]
                    if value in error
                ],
            )
            if git.returncode != 0:
                recorder.record(
                    event="probe_end", success=False, reason="sandbox_git_preflight"
                )
                return False
            proc = subprocess.Popen(
                command,
                cwd=directory / "workspace",
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                start_new_session=True,
            )
            try:
                _, stderr = proc.communicate(timeout=90)
            except subprocess.TimeoutExpired:
                os.killpg(proc.pid, signal.SIGTERM)
                try:
                    _, stderr = proc.communicate(timeout=5)
                except subprocess.TimeoutExpired:
                    os.killpg(proc.pid, signal.SIGKILL)
                    _, stderr = proc.communicate()
                recorder.record(event="probe_timeout")
            for line in stderr.decode("utf-8", "replace").splitlines():
                if line in {
                    "PROBE_STAGE environment_checked",
                    "PROBE_STAGE workspace_ready",
                    "PROBE_STAGE open_failed_launch",
                    "PROBE_STAGE open_failed_auth",
                    "PROBE_STAGE open_failed_rpc",
                    "PROBE_STAGE open_failed_connection",
                    "PROBE_STAGE open_failed_manual_policy",
                    "PROBE_STAGE open_failed_other",
                    "PROBE_STAGE session_opened",
                    "PROBE_STAGE turn_finished",
                    "PROBE_STAGE trimmed_response_verified",
                    "PROBE_STAGE resume_started",
                    "PROBE_STAGE resume_failed",
                    "PROBE_STAGE resume_succeeded",
                    "PROBE_STAGE local_prompt_not_duplicated",
                    "PROBE_STAGE replay_not_reconciled",
                    "PROBE_STAGE replay_text_matches",
                    "PROBE_STAGE replay_text_different",
                    "PROBE_STAGE replay_text_unavailable",
                    "PROBE_STAGE replay_other_content_uncompared",
                    "PROBE_STAGE replay_paged_both_roles",
                    "PROBE_STAGE cli_home_copied",
                    "PROBE_STAGE restored_history_matches",
                    "PROBE_STAGE restored_session_resumed",
                    "PROBE_STAGE restored_follow_up_verified",
                }:
                    recorder.record(
                        event="engine_stage", stage=line.removeprefix("PROBE_STAGE ")
                    )
                if line in {
                    "PROBE_HINT workspace",
                    "PROBE_HINT directory",
                    "PROBE_HINT agent",
                    "PROBE_HINT session",
                    "PROBE_HINT storage",
                    "PROBE_HINT protocol",
                    "PROBE_HINT canonical",
                    "PROBE_HINT denied",
                    "PROBE_HINT not_found",
                    "PROBE_HINT timeout",
                    "PROBE_HINT permission",
                    "PROBE_HINT auth",
                    "PROBE_HINT launch",
                    "PROBE_HINT event",
                    "PROBE_HINT agent_start",
                    "PROBE_HINT database",
                    "PROBE_HINT git",
                    "PROBE_HINT environment",
                    "PROBE_HINT model",
                    "PROBE_HINT absolute",
                    "PROBE_HINT file",
                    "PROBE_HINT sqlite",
                    "PROBE_HINT not_permitted",
                    "PROBE_HINT missing",
                    "PROBE_HINT unsupported",
                    "PROBE_HINT invalid",
                    "PROBE_HINT io_denied",
                    "PROBE_HINT io_not_found",
                    "PROBE_HINT io_other",
                }:
                    recorder.record(
                        event="engine_error_category",
                        category=line.removeprefix("PROBE_HINT "),
                    )
            recorder.record(
                event="engine_test_exit",
                status=proc.returncode,
                model_requests=gate.requests,
                external_model_requests=0 if synthetic else gate.requests,
                rejected_model_requests=len(rejected),
            )
            context_ok = not (synthetic and follow_up) or (
                len(context_checks) == 1 and all(context_checks[0].values())
            )
            success = (
                proc.returncode == 0
                and gate.requests == request_limit
                and not rejected
                and getattr(gate, "last_error_status", None) is None
                and context_ok
            )
    recorder.record(event="probe_end", success=success)
    return success


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-binary", type=Path, required=True)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument(
        "--follow-up",
        action="store_true",
        help="send one additional bounded model request after restoring the session",
    )
    parser.add_argument(
        "--synthetic-provider",
        action="store_true",
        help="use a loopback-only synthetic provider; do not call an external model",
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                success = run(
                    args.test_binary,
                    output,
                    follow_up=args.follow_up,
                    synthetic=args.synthetic_provider,
                )
            except Exception as error:
                output.write(
                    json.dumps({"event": "probe_error", "type": type(error).__name__})
                    + "\n"
                )
                print(
                    "Engine probe stopped; only the error type was recorded.",
                    file=sys.stderr,
                )
                return 1
    except OSError:
        print("Cannot create new output file.", file=sys.stderr)
        return 1
    print("Engine probe finished; structural metadata only.")
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
