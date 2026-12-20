#!/usr/bin/env python3
"""One bounded synthetic turn through installed Chrome, Rust and Copilot CLI.

The CLI and Rust fixture run in a temporary macOS sandbox and receive only a
gateway-specific key. The real upstream key stays in this process. Output is
structural metadata; login credentials, request bodies and model text are never
recorded. This probe contacts OpenAI when --run-model is explicitly supplied.
"""

import argparse
import base64
import json
import os
import queue
import select
import shutil
import signal
import ssl
import subprocess
import sys
import tempfile
import threading
import time
from pathlib import Path
from urllib.parse import urlparse
from urllib.request import HTTPSHandler, ProxyHandler, build_opener

from probe_copilot_interactions import Recorder
from probe_copilot_tool_provider import SyntheticProvider
from probe_openai_gate import ModelGate
from probe_safety import node_root_for, open_private_log

MODEL = "gpt-6-luna"
MARKER = b"SYNTHETIC_CHROME_OK"
REFERENCE_FILE = "acp-reference-fixture.txt"
REFERENCE_CONTENT = "ACP_SYNTHETIC_FILE_CONTENT_7F23"
REFERENCE_PROMPT = "ACP_REFERENCE_PROBE"


def run_headless_browser(node, root, setup, directory, browser_env, recorder):
    browser = subprocess.Popen(
        [str(node), str(root / "test" / "browser-real-copilot.mjs")],
        text=True,
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        env=browser_env,
        start_new_session=True,
        cwd=directory / "workspace",
    )
    try:
        browser_stdout, _ = browser.communicate(json.dumps(setup), timeout=180)
    except subprocess.TimeoutExpired:
        os.killpg(browser.pid, signal.SIGTERM)
        try:
            browser.communicate(timeout=3)
        except subprocess.TimeoutExpired:
            os.killpg(browser.pid, signal.SIGKILL)
            browser.communicate(timeout=3)
        raise
    try:
        value = json.loads(browser_stdout)
        allowed = {
            "event",
            "authenticated",
            "user_visible",
            "assistant_visible",
            "marker_after_trim",
            "end_turn",
            "permission_seen",
            "workspace_added",
            "diff_visible",
            "second_workspace",
            "session_resumed",
            "history_reloaded",
            "success",
            "stage",
            "diagnostic_user",
            "diagnostic_assistant",
            "diagnostic_marker",
            "diagnostic_marker_exact",
            "diagnostic_idle",
            "diagnostic_permission_closed",
        }
        stages = {
            "start",
            "start_chrome",
            "discover_page",
            "connect_debugger",
            "navigate",
            "authenticate",
            "open_session",
            "submit",
            "approval",
            "wait_turn",
            "files",
            "diff",
            "second_workspace",
            "resume",
            "resume_row",
            "resume_view",
            "resume_dialog",
            "resume_active",
            "reload",
            "completed",
        }
        if (
            not isinstance(value, dict)
            or set(value) != allowed
            or value["event"] != "chrome_turn"
            or value["stage"] not in stages
            or any(
                not isinstance(value[name], bool)
                for name in allowed - {"event", "stage"}
            )
        ):
            raise ValueError("invalid browser result")
        recorder.record(**value)
        return value
    except (ValueError, json.JSONDecodeError):
        recorder.record(event="chrome_result_unavailable")
        return None


def run_visible_browser(binary, setup, directory, browser_env, recorder):
    # The native launcher receives the HTTPS address through stdin.
    launch_env = {**browser_env, "ACP_TEST_BROWSER_MODEL_PROBE": "1"}
    launched = subprocess.run(
        [
            str(binary),
            "--ignored",
            "--exact",
            "open_normal_browser_fixture",
            "--nocapture",
        ],
        input=json.dumps({"address": setup["address"]}) + "\n",
        text=True,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        timeout=25,
        env=launch_env,
        cwd=directory / "workspace",
    )
    recorder.record(event="normal_chrome_launcher", success=launched.returncode == 0)
    if launched.returncode != 0:
        return None
    print("ACPBROWSER_LIVE_PORT=" + setup["address"].rsplit(":", 1)[1], flush=True)
    observed = False
    deadline = time.monotonic() + 600
    while time.monotonic() < deadline:
        ready, _, _ = select.select(
            [sys.stdin], [], [], min(30, max(0, deadline - time.monotonic()))
        )
        if ready:
            observed = sys.stdin.readline().strip() == "observed-success"
            break
    recorder.record(event="normal_chrome_operator_observation", success=observed)
    return {"success": observed}


def run(
    binary,
    supervisor,
    output,
    use_model,
    visible,
    allow_workspace_ancestors,
    ui_start,
    tool_decision=None,
    session_info=False,
    reference=False,
    reference_only=False,
    headless_existing_ui=False,
    selected_cli=False,
):
    root = Path(__file__).resolve().parent.parent
    binary = binary.resolve(strict=True)
    supervisor = supervisor.resolve(strict=True)
    target = (root / "target").resolve()
    if (
        sys.platform != "darwin"
        or not binary.is_relative_to(target / "debug" / "deps")
        or not supervisor.is_relative_to(target)
        or not binary.is_file()
        or not supervisor.is_file()
        or not os.access(binary, os.X_OK)
        or not os.access(supervisor, os.X_OK)
    ):
        raise RuntimeError("local macOS fixture and supervisor are required")
    node, copilot = shutil.which("node"), shutil.which("copilot")
    key = os.environ.get("COPILOT_PROVIDER_API_KEY")
    provider = urlparse(os.environ.get("COPILOT_PROVIDER_BASE_URL", ""))
    if not node or not copilot:
        raise RuntimeError("installed CLI and Node are required")
    if use_model and (
        not key
        or key != os.environ.get("OPENAI_API_KEY")
        or os.environ.get("COPILOT_PROVIDER_TYPE", "").lower() != "openai"
        or provider.scheme != "https"
        or provider.hostname != "api.openai.com"
    ):
        raise RuntimeError("configured official OpenAI provider is required")
    node = Path(node).resolve(strict=True)
    node_root = node_root_for(node)
    copilot = Path(copilot).resolve(strict=True)
    chrome = Path("/Applications/Google Chrome.app/Contents/MacOS/Google Chrome")
    if not chrome.is_file():
        raise RuntimeError("installed Google Chrome is required")

    recorder = Recorder(output)
    recorder.record(
        event="probe_start",
        mode="chrome_real_copilot_reference"
        if reference
        else "chrome_real_copilot_session_info"
        if session_info
        else "chrome_real_copilot_model"
        if use_model
        else "chrome_real_copilot_synthetic_provider",
        model=MODEL,
        model_requests_permitted=1 if use_model else 0,
        output_tokens_cap=1024 if use_model else None,
        browser="normal_profile" if visible else "isolated_headless",
        ui="existing" if visible or headless_existing_ui else "development",
        allow_workspace_ancestors=allow_workspace_ancestors,
        session_start="browser" if ui_start else "fixture",
        synthetic_tool_decision=tool_decision,
        selected_cli=selected_cli,
        reference_only=reference_only,
        output="structural_metadata_only",
    )
    observations = []
    reference_observations = []

    def observe(body, ordinal):
        seen = ordinal == 1 and MARKER in body
        observations.append(seen)
        recorder.record(event="model_input_marker", marker_present=seen)

    def observe_reference(value, ordinal):
        # Examine only the provider's input field and retain boolean evidence.
        # The body, path, one-time code, key, and other input are not recorded.
        encoded = json.dumps(value.get("input"), ensure_ascii=False)
        observation = {
            "prompt_marker_present": REFERENCE_PROMPT in encoded,
            "file_name_present": REFERENCE_FILE in encoded,
            "file_content_marker_present": REFERENCE_CONTENT in encoded,
        }
        reference_observations.append(observation)
        recorder.record(
            event="synthetic_reference_input", ordinal=ordinal, **observation
        )

    with tempfile.TemporaryDirectory(prefix="acp-chrome-copilot-") as temporary:
        directory = Path(temporary).resolve()
        for name in ("home", "cache", "workspace"):
            (directory / name).mkdir()
        selected_path = copilot
        fallback_marker = directory / "unexpected-automatic-cli"
        search_directories = []
        if selected_cli:
            # The explicit choice has a different name from `copilot`. A
            # deliberately failing synthetic fallback proves that ignoring
            # the saved path cannot accidentally pass via PATH discovery.
            selected_path = directory / "selected-agent"
            selected_path.symlink_to(copilot)
            fallback_dir = directory / "fallback-bin"
            fallback_dir.mkdir()
            fallback = fallback_dir / "copilot"
            fallback.write_text(
                '#!/bin/sh\nprintf fallback > "$ACP_PROBE_FALLBACK_MARKER"\nexit 90\n',
                encoding="utf-8",
            )
            fallback.chmod(0o700)
            search_directories.append(str(fallback_dir))
        if headless_existing_ui and ui_start:
            (directory / "workspace-two").mkdir()
        if reference:
            (directory / "workspace" / REFERENCE_FILE).write_text(
                REFERENCE_CONTENT + "\n", encoding="utf-8"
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
        subprocess.run(
            [
                str(git),
                "-c",
                "core.hooksPath=/dev/null",
                "-c",
                "init.defaultBranch=main",
                "init",
                "-q",
                "--template=",
            ],
            cwd=directory / "workspace",
            env={
                "HOME": str(directory / "home"),
                "PATH": "/usr/bin:/bin",
                "LC_ALL": "C",
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_CONFIG_GLOBAL": "/dev/null",
                "GIT_TERMINAL_PROMPT": "0",
            },
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=True,
        )
        if headless_existing_ui and ui_start:
            (directory / "workspace" / "synthetic-edit.txt").write_text(
                "before\n", encoding="utf-8"
            )
            git_env = {
                "HOME": str(directory / "home"),
                "PATH": "/usr/bin:/bin",
                "LC_ALL": "C",
                "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_CONFIG_GLOBAL": "/dev/null",
                "GIT_TERMINAL_PROMPT": "0",
            }
            for args in (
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
                subprocess.run(
                    [str(git), "-c", "core.hooksPath=/dev/null", *args],
                    cwd=directory / "workspace",
                    env=git_env,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=10,
                    check=True,
                )
            # Seed a working-tree change for the Git diff viewer.
            (directory / "workspace" / "synthetic-edit.txt").write_text(
                "after\n", encoding="utf-8"
            )
        denied_base = Path("/private/var/folders")
        parents = (
            [
                parent
                for parent in directory.parents
                if parent == denied_base or denied_base in parent.parents
            ]
            if allow_workspace_ancestors
            else []
        )
        parent_exceptions = "".join(
            f'(require-not (literal (param "SAFE_PARENT_{index}")))'
            for index in range(len(parents))
        )
        policy = (
            "(version 1)(allow default)"
            '(deny network-outbound)(allow network-outbound (remote ip "localhost:*"))'
            '(deny file-write* (require-all (require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (literal "/dev/null"))))'
            "(deny file-read-data (require-all "
            '(require-any (subpath "/Users")(subpath "/Volumes")(subpath "/private/var/folders")'
            '(subpath "/private/tmp")) '
            '(require-not (subpath (param "TASK_TEMP"))) '
            + parent_exceptions
            + '(require-not (subpath (param "NODE_ROOT"))) '
            '(require-not (literal (param "TEST_BINARY"))) '
            '(require-not (literal (param "SUPERVISOR_BINARY"))) '
            '(require-not (literal (param "COPILOT_BINARY")))))'
        )
        gate_context = (
            ModelGate(
                MODEL,
                key,
                recorder.record,
                max_requests=1,
                observe_request=observe,
                isolate_client_key=True,
            )
            if use_model
            else SyntheticProvider(
                recorder.record,
                tool_call=bool(tool_decision),
                text_only=not tool_decision,
                observe_request=observe_reference if reference else None,
            )
        )
        with gate_context as gate:
            client_key = gate.client_key if use_model else gate.key
            env = {
                name: os.environ[name]
                for name in ("LANG", "LC_ALL")
                if name in os.environ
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
                    "COPILOT_PROVIDER_API_KEY": client_key,
                    "OPENAI_API_KEY": client_key,
                    "COPILOT_PROVIDER_BASE_URL": gate.base_url,
                    "ACP_TEST_BROWSER_MODEL_PROBE": "1",
                    "ACP_PROBE_ROOT": str(directory),
                    "ACP_PROBE_UI": "existing"
                    if visible or headless_existing_ui
                    else "development",
                    "ACP_PROBE_UI_START": "1" if ui_start else "0",
                    "ACP_PROBE_SELECTED_CLI": "1" if selected_cli else "0",
                    "ACP_PROBE_START_EMPTY": "1"
                    if headless_existing_ui and ui_start
                    else "0",
                    "ACP_PROBE_COPILOT": str(selected_path),
                    "ACP_TEST_SUPERVISOR": str(supervisor),
                    "ACP_PROBE_FALLBACK_MARKER": str(fallback_marker),
                    "PATH": os.pathsep.join(
                        [
                            *search_directories,
                            str(git.parent),
                            str(node.parent),
                            *([] if selected_cli else ["/opt/homebrew/bin"]),
                            "/usr/bin",
                            "/bin",
                        ]
                    ),
                }
            )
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
                f"SUPERVISOR_BINARY={supervisor}",
                "-D",
                f"COPILOT_BINARY={copilot}",
            ]
            for index, parent in enumerate(parents):
                command.extend(["-D", f"SAFE_PARENT_{index}={parent}"])
            command.extend(
                [
                    str(binary),
                    "--ignored",
                    "--exact",
                    "model_browser_fixture",
                    "--nocapture",
                ]
            )
            process = subprocess.Popen(
                command,
                cwd=directory / "workspace",
                env=env,
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.DEVNULL,
                text=True,
                start_new_session=True,
                bufsize=1,
            )
            stdin, stdout = process.stdin, process.stdout
            assert stdin is not None and stdout is not None  # Both streams use PIPE.
            lines: queue.Queue[str] = queue.Queue()
            reader = threading.Thread(
                target=lambda: [lines.put(line) for line in stdout], daemon=True
            )
            reader.start()
            ready = False
            browser_result = None
            fixture_exit = None
            try:
                deadline = time.monotonic() + 45
                while time.monotonic() < deadline:
                    if process.poll() is not None and lines.empty():
                        break
                    try:
                        line = lines.get(timeout=0.2)
                    except queue.Empty:
                        continue
                    if line.startswith("ACPBROWSER_GIT_PREFLIGHT="):
                        result = line.split("=", 1)[1].strip()
                        recorder.record(
                            event="git_preflight",
                            result=result
                            if result
                            in {
                                "ok",
                                "not_git",
                                "workspace_open",
                                "workspace_denied",
                                "workspace_missing",
                                "repository",
                                "object_format",
                                "index",
                                "executable",
                                "other",
                            }
                            else "invalid",
                        )
                    if line.startswith("ACPBROWSER_MODEL_FIXTURE="):
                        setup = json.loads(line.split("=", 1)[1])
                        setup["expectedMarker"] = (
                            "SYNTHETIC_CHROME_OK" if use_model else "SYNTHETIC_DONE"
                        )
                        setup["ui"] = (
                            "existing" if headless_existing_ui else "development"
                        )
                        setup["uiStart"] = bool(ui_start)
                        setup["toolDecision"] = tool_decision
                        if headless_existing_ui and ui_start:
                            # Only the child browser receives this temporary path, via stdin.
                            setup["workspace"] = str(directory / "workspace")
                            setup["workspaceTwo"] = str(directory / "workspace-two")
                        ready = True
                        break
                recorder.record(event="fixture_ready", success=ready)
                if ready:
                    # Verify the isolated fixture using its public CA.
                    try:
                        context = ssl.create_default_context(
                            cadata=base64.b64decode(setup["ca"], validate=True)
                        )
                        with build_opener(
                            ProxyHandler({}), HTTPSHandler(context=context)
                        ).open(setup["url"], timeout=3) as response:
                            reachable = response.status == 200
                    except OSError:
                        reachable = False
                    recorder.record(event="fixture_http", success=reachable)
                    # No provider credentials are included in the browser
                    # environment. The headless case uses a temporary profile.
                    browser_env = {
                        "HOME": os.environ.get("HOME", str(directory / "home")),
                        "TMPDIR": str(directory),
                        "PATH": "/usr/bin:/bin",
                        "NO_PROXY": "127.0.0.1,localhost",
                        "no_proxy": "127.0.0.1,localhost",
                    }
                    browser_result = (
                        run_visible_browser(
                            binary, setup, directory, browser_env, recorder
                        )
                        if visible
                        else run_headless_browser(
                            node, root, setup, directory, browser_env, recorder
                        )
                    )
            except subprocess.TimeoutExpired:
                recorder.record(event="chrome_timeout")
            finally:
                if process.poll() is None:
                    try:
                        stdin.write("stop\n")
                        stdin.flush()
                        process.wait(timeout=15)
                    except (OSError, subprocess.TimeoutExpired):
                        os.killpg(process.pid, signal.SIGTERM)
                        try:
                            process.wait(timeout=3)
                        except subprocess.TimeoutExpired:
                            os.killpg(process.pid, signal.SIGKILL)
                            process.wait(timeout=3)
                fixture_exit = process.returncode
            marker_ok = True
            if tool_decision:
                marker = directory / "workspace" / "acp_interaction_marker.txt"
                marker_ok = (
                    not marker.is_symlink()
                    and marker.is_file()
                    and marker.read_bytes() == b"acp_probe"
                    if tool_decision == "allow"
                    else not marker.exists() and not marker.is_symlink()
                )
                recorder.record(
                    event="synthetic_tool_result",
                    decision=tool_decision,
                    expected_marker_state=marker_ok,
                )
            fixture_preserved = True
            if headless_existing_ui and ui_start:
                edited = directory / "workspace" / "synthetic-edit.txt"
                fixture_preserved = (
                    not edited.is_symlink()
                    and edited.is_file()
                    and edited.read_bytes() == b"after\n"
                )
                recorder.record(
                    event="synthetic_file_result", expected_content=fixture_preserved
                )
            fallback_used = fallback_marker.exists() or fallback_marker.is_symlink()
            if selected_cli:
                recorder.record(
                    event="selected_cli_resolution",
                    automatic_fallback_used=fallback_used,
                )
            # Copilot stops immediately on rejection but requests a follow-up
            # synthetic response after the fixed command is allowed.
            expected_requests = (
                0 if session_info else 2 if tool_decision == "allow" else 1
            )
            success = (
                ready
                and reachable
                and browser_result is not None
                and browser_result["success"]
                and gate.requests == expected_requests
                and marker_ok
                and fixture_preserved
                and (not selected_cli or not fallback_used)
                and (
                    not reference
                    or (
                        len(reference_observations) == 1
                        and (
                            reference_only
                            or reference_observations[0]["prompt_marker_present"]
                        )
                    )
                )
                and (
                    not use_model
                    or (observations == [True] and gate.last_error_status is None)
                )
                and fixture_exit == 0
            )
            recorder.record(
                event="probe_end",
                success=success,
                model_attempts=gate.requests if use_model else 0,
                synthetic_provider_attempts=0 if use_model else gate.requests,
                fixture_exit_status=fixture_exit,
            )
            return success


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--test-binary", required=True, type=Path)
    parser.add_argument("--supervisor-binary", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path)
    mode = parser.add_mutually_exclusive_group(required=True)
    mode.add_argument(
        "--run-model",
        action="store_true",
        help="allow at most one gpt-6-luna model request",
    )
    mode.add_argument(
        "--synthetic",
        action="store_true",
        help="use a local fixed response with no model request",
    )
    mode.add_argument(
        "--synthetic-tool",
        choices=("allow", "reject"),
        help="local-only fixed tool request, then verify a temporary marker",
    )
    mode.add_argument(
        "--synthetic-session-info",
        action="store_true",
        help="check /session info through the real CLI with zero provider requests",
    )
    mode.add_argument(
        "--synthetic-reference",
        action="store_true",
        help="inspect a fixed synthetic file reference with a local-only provider",
    )
    parser.add_argument(
        "--visible",
        action="store_true",
        help="open normal Chrome and wait for an operator observation",
    )
    parser.add_argument(
        "--headless-existing-ui",
        action="store_true",
        help="exercise the existing interface in isolated headless Chrome with a synthetic provider",
    )
    parser.add_argument(
        "--synthetic-allow-workspace-ancestors",
        action="store_true",
        help="for a local-only synthetic comparison, permit directory reads on exact workspace ancestors",
    )
    parser.add_argument(
        "--ui-start",
        action="store_true",
        help="create the session through the normal Chrome UI",
    )
    parser.add_argument(
        "--selected-cli",
        action="store_true",
        help="use a saved explicit CLI choice in the isolated store",
    )
    parser.add_argument(
        "--reference-only",
        action="store_true",
        help="send only the selected synthetic file link",
    )
    args = parser.parse_args()
    if args.run_model and args.synthetic_allow_workspace_ancestors:
        parser.error("workspace ancestor access is only allowed with --synthetic")
    if args.headless_existing_ui and (
        args.visible
        or args.run_model
        or args.synthetic_session_info
        or args.synthetic_reference
    ):
        parser.error(
            "--headless-existing-ui requires an isolated synthetic text or tool scenario"
        )
    if args.ui_start and not (args.visible or args.headless_existing_ui):
        parser.error("--ui-start requires --visible or --headless-existing-ui")
    if args.selected_cli and (
        not args.headless_existing_ui or not args.ui_start or not args.synthetic_tool
    ):
        parser.error(
            "--selected-cli requires the isolated existing-UI synthetic tool workflow"
        )
    if args.synthetic_tool and not (args.visible or args.headless_existing_ui):
        parser.error("--synthetic-tool requires --visible or --headless-existing-ui")
    if args.synthetic_session_info and (not args.visible or args.ui_start):
        parser.error(
            "--synthetic-session-info requires --visible and a fixture-started session"
        )
    if args.synthetic_reference and (not args.visible or args.ui_start):
        parser.error(
            "--synthetic-reference requires --visible and a fixture-started session"
        )
    if args.reference_only and not args.synthetic_reference:
        parser.error("--reference-only requires --synthetic-reference")
    with open_private_log(args.output) as output:
        return (
            0
            if run(
                args.test_binary,
                args.supervisor_binary,
                output,
                args.run_model,
                args.visible,
                args.synthetic_allow_workspace_ancestors,
                args.ui_start,
                args.synthetic_tool,
                args.synthetic_session_info,
                args.synthetic_reference,
                args.reference_only,
                args.headless_existing_ui,
                args.selected_cli,
            )
            else 1
        )


if __name__ == "__main__":
    sys.exit(main())
