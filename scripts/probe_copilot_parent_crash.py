#!/usr/bin/env python3
"""Observe a bounded real-Copilot tool after its synthetic controller dies.

The fixed command writes only to a temporary workspace. A synthetic provider,
temporary homes and a macOS sandbox deny external model and network access.
The output contains only fixed event names, booleans and counts.
"""

import argparse
import json
import os
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from probe_copilot_interactions import Recorder
from probe_copilot_tool_provider import SyntheticProvider
from probe_safety import node_root_for, open_private_log


def run(
    binary,
    output,
    fixture=False,
    supervisor=None,
    kill_supervisor=False,
    kill_group_guard=False,
):
    root = Path(__file__).resolve().parent.parent
    binary = binary.resolve(strict=True)
    if (
        sys.platform != "darwin"
        or not binary.is_relative_to((root / "target" / "debug" / "deps").resolve())
        or not binary.is_file()
        or not os.access(binary, os.X_OK)
    ):
        raise RuntimeError("a local macOS test binary is required")
    if supervisor is not None:
        supervisor = supervisor.resolve(strict=True)
        packaged_preview = (
            supervisor.is_relative_to((root / "target").resolve())
            and supervisor.name == "acp-local-ide-preview-app"
            and supervisor.parent.name == "MacOS"
            and supervisor.parent.parent.name == "Contents"
            and supervisor.parent.parent.parent.suffix == ".app"
        )
        if (
            not (
                supervisor.is_relative_to((root / "target" / "debug").resolve())
                or packaged_preview
            )
            or not supervisor.is_file()
            or not os.access(supervisor, os.X_OK)
        ):
            raise RuntimeError("a local development supervisor or preview is required")
    if (kill_supervisor or kill_group_guard) and (supervisor is None or not fixture):
        raise RuntimeError("supervisor-failure probe requires the isolated fixture")
    if kill_supervisor and kill_group_guard:
        raise RuntimeError("only one failure mode can be selected")
    node, copilot = shutil.which("node"), shutil.which("copilot")
    if not node or (not fixture and not copilot):
        raise RuntimeError("Copilot and Node are required")
    node_root = node_root_for(node)
    recorder = Recorder(output)
    recorder.record(
        event="probe_start",
        mode="group_guard_crash"
        if kill_group_guard
        else "supervisor_crash"
        if kill_supervisor
        else "parent_crash_with_stubborn_fixture"
        if fixture
        else "parent_crash_during_synthetic_tool",
        supervised=supervisor is not None,
        model_requests_permitted=0,
    )
    with tempfile.TemporaryDirectory(prefix="acp-parent-crash-") as temporary:
        directory = Path(temporary).resolve()
        for name in ("home", "cache", "cli", "workspace"):
            (directory / name).mkdir()
        if fixture:
            shutil.copyfile(
                root / "test" / "fake-copilot.mjs", directory / "fake-copilot.mjs"
            )
        found = subprocess.run(
            ["/usr/bin/xcrun", "--find", "git"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=True,
        )
        git = Path(found.stdout.decode("utf-8").strip())
        if not git.is_absolute() or not git.is_file():
            raise RuntimeError("Git unavailable")
        policy = (
            "(version 1)(allow default)"
            '(deny network-outbound)(allow network-outbound (remote ip "localhost:*"))'
            '(deny file-write* (require-all (require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (literal "/dev/null"))))'
            "(deny file-read-data (require-all "
            '(require-any (subpath "/Users")(subpath "/Volumes")(subpath "/private/var/folders")) '
            '(require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (subpath (param "NODE_ROOT"))) '
            '(require-not (literal (param "TEST_BINARY"))) '
            '(require-not (literal (param "SUPERVISOR_BINARY")))))'
        )
        with SyntheticProvider(
            recorder.record, tool_call=True, crash_tool=True
        ) as gate:
            env = {
                key: os.environ[key] for key in ("LANG", "LC_ALL") if key in os.environ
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
                    "NO_PROXY": "127.0.0.1,localhost",
                    "no_proxy": "127.0.0.1,localhost",
                    "COPILOT_PROVIDER_TYPE": "openai",
                    "COPILOT_PROVIDER_WIRE_API": "responses",
                    "COPILOT_PROVIDER_API_KEY": gate.key,
                    "OPENAI_API_KEY": gate.key,
                    "COPILOT_PROVIDER_BASE_URL": gate.base_url,
                    "PATH": os.pathsep.join(
                        [
                            str(git.parent),
                            str(node_root / "bin"),
                            "/opt/homebrew/bin",
                            "/usr/bin",
                            "/bin",
                        ]
                    ),
                    "ACP_LOCAL_IDE_CRASH_PROBE": "1",
                    "ACP_CRASH_PROBE_ROOT": str(directory),
                }
            )
            if fixture:
                env["ACP_LOCAL_IDE_CRASH_FIXTURE"] = "1"
            if supervisor is not None:
                env["ACP_CRASH_SUPERVISOR"] = str(supervisor)
            command = [
                "/usr/bin/sandbox-exec",
                "-p",
                policy,
                "-D",
                f"TASK_TEMP={directory}",
                "-D",
                f"NODE_ROOT={node_root}",
                "-D",
                f"TEST_BINARY={binary}",
                "-D",
                f"SUPERVISOR_BINARY={supervisor or binary}",
                str(binary),
                "--ignored",
                "--exact",
                "engine::tests::real_copilot_parent_crash_probe_helper",
                "--nocapture",
            ]
            process = subprocess.Popen(
                command,
                cwd=directory / "workspace",
                env=env,
                stdin=subprocess.DEVNULL,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                start_new_session=True,
            )
            own_group = os.getpgrp()
            group = process.pid
            checked_group = False
            checked_guard = False
            guard_pid = None
            agent_pid = None
            agent_group = None
            try:
                ready = directory / "probe-ready.json"
                deadline = time.monotonic() + 25
                while (
                    not ready.exists()
                    and process.poll() is None
                    and time.monotonic() < deadline
                ):
                    time.sleep(0.02)
                if not ready.exists() or process.poll() is not None:
                    raise RuntimeError("synthetic tool did not start")
                data = ready.read_bytes()
                if len(data) > 1024:
                    raise RuntimeError("invalid probe readiness")
                ready_data = json.loads(data)
                pid = ready_data.get("agentPid")
                supervisor_pid = ready_data.get("supervisorPid")
                guard_pid = ready_data.get("guardPid")
                if not isinstance(pid, int) or isinstance(pid, bool) or pid <= 1:
                    raise RuntimeError("invalid agent PID")
                if (
                    not isinstance(guard_pid, int)
                    or isinstance(guard_pid, bool)
                    or guard_pid <= 1
                ):
                    raise RuntimeError("invalid guard PID")
                if (
                    not isinstance(supervisor_pid, int)
                    or isinstance(supervisor_pid, bool)
                    or supervisor_pid <= 1
                ):
                    raise RuntimeError("invalid supervisor PID")
                agent_pid = pid
                agent_group = os.getpgid(pid)
                supervisor_group = os.getpgid(supervisor_pid)
                checked_guard = group != own_group and os.getpgid(guard_pid) == group
                checked_group = checked_guard and os.getpgid(process.pid) == group
                checked_group = checked_group and (
                    (
                        supervisor is None
                        and supervisor_group == group
                        and agent_group == group
                        and pid == supervisor_pid
                    )
                    or (
                        supervisor is not None
                        and supervisor_pid not in {pid, guard_pid, process.pid}
                        and supervisor_group in {group, supervisor_pid}
                        and agent_group not in {group, own_group, supervisor_group}
                        and os.getpgid(agent_group) == agent_group
                    )
                )
                recorder.record(
                    event="ready",
                    isolated_process_groups_verified=checked_group,
                    supervisor_has_separate_group=supervisor is not None
                    and supervisor_group == supervisor_pid,
                )
                if not checked_group:
                    # The helper has a bounded natural shutdown. Do not signal
                    # an unknown process group or infer an agent identity.
                    process.wait(timeout=35)
                    raise RuntimeError("isolated process group was not confirmed")
                done = directory / "workspace" / "acp_crash_done.txt"
                if done.exists():
                    raise RuntimeError("synthetic command already completed")
                if kill_supervisor or kill_group_guard:
                    killed_pid = supervisor_pid if kill_supervisor else agent_group
                    if kill_group_guard and os.getpgid(killed_pid) != killed_pid:
                        raise RuntimeError(
                            "agent group guard identity was not confirmed"
                        )
                    os.kill(killed_pid, signal.SIGKILL)
                    deadline = time.monotonic() + 5
                    confirmed = False
                    while time.monotonic() < deadline:
                        state = subprocess.run(
                            ["/bin/ps", "-o", "stat=", "-p", str(killed_pid)],
                            capture_output=True,
                            text=True,
                            timeout=2,
                        ).stdout.strip()
                        if not state or state.startswith("Z"):
                            confirmed = True
                            break
                        time.sleep(0.02)
                    if not confirmed:
                        raise RuntimeError(
                            "monitored helper termination was not confirmed"
                        )
                else:
                    os.kill(process.pid, signal.SIGKILL)
                    process.wait(timeout=5)
                    if process.returncode != -signal.SIGKILL:
                        raise RuntimeError("parent termination was not confirmed")
                confirmed_ns = time.time_ns()
                deadline = time.monotonic() + 7
                while not done.exists() and time.monotonic() < deadline:
                    time.sleep(0.02)
                completed = done.is_file() and done.read_bytes() == b"completed"
                after_confirmation = (
                    completed and done.stat().st_mtime_ns >= confirmed_ns
                )
                try:
                    agent_alive = os.getpgid(pid) == agent_group
                except ProcessLookupError:
                    agent_alive = False
                recorder.record(
                    event="observation",
                    parent_sigkill_confirmed=not (kill_supervisor or kill_group_guard),
                    supervisor_sigkill_confirmed=kill_supervisor,
                    group_guard_sigkill_confirmed=kill_group_guard,
                    completion_marker_after_parent_exit=after_confirmation,
                    completion_marker_present=completed,
                    agent_in_original_group_after_wait=agent_alive,
                    instance_lock_remained=(
                        directory / "data" / "instance.lock"
                    ).exists(),
                    synthetic_provider_requests=gate.requests,
                )
                return True
            finally:
                if checked_guard and guard_pid is not None:
                    # The checked group is the fresh, private test session.
                    # The live guard keeps its group ID allocated until cleanup.
                    try:
                        if os.getpgid(guard_pid) == group:
                            os.killpg(group, signal.SIGKILL)
                    except ProcessLookupError:
                        pass
                elif process.poll() is None:
                    try:
                        process.wait(timeout=35)
                    except subprocess.TimeoutExpired:
                        process.kill()
                        process.wait(timeout=5)
                if process.poll() is None:
                    process.wait(timeout=5)
                if (
                    supervisor is not None
                    and fixture
                    and agent_pid is not None
                    and agent_group is not None
                ):
                    # The fixture has its own bounded lifetime. Do not signal
                    # a process group outside the independently checked test group.
                    deadline = time.monotonic() + 14
                    while time.monotonic() < deadline:
                        try:
                            if os.getpgid(agent_pid) != agent_group:
                                break
                        except ProcessLookupError:
                            break
                        time.sleep(0.05)
                    else:
                        raise RuntimeError("fixture agent cleanup was not confirmed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-binary", type=Path, required=True)
    parser.add_argument(
        "--output", type=Path, required=True, help="new metadata-only JSONL file"
    )
    parser.add_argument(
        "--fixture",
        action="store_true",
        help="use a synthetic agent that deliberately ignores EOF",
    )
    parser.add_argument(
        "--supervisor-binary", type=Path, help="enable a local development supervisor"
    )
    failures = parser.add_mutually_exclusive_group()
    failures.add_argument(
        "--kill-supervisor",
        action="store_true",
        help="test supervisor death with the bounded fixture",
    )
    failures.add_argument(
        "--kill-group-guard",
        action="store_true",
        help="test group-guard death with the bounded fixture",
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                success = run(
                    args.test_binary,
                    output,
                    fixture=args.fixture,
                    supervisor=args.supervisor_binary,
                    kill_supervisor=args.kill_supervisor,
                    kill_group_guard=args.kill_group_guard,
                )
            except Exception as error:
                output.write(
                    json.dumps({"event": "probe_error", "type": type(error).__name__})
                    + "\n"
                )
                print(
                    "Probe stopped; only the error type was recorded.", file=sys.stderr
                )
                return 1
    except OSError:
        print("Cannot create new output file.", file=sys.stderr)
        return 1
    print("Parent-crash probe finished; structural metadata only.")
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
