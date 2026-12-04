#!/usr/bin/env python3
"""Probe two ACP sessions in one isolated Copilot process.

Only fixed event names, counts and boolean comparisons are recorded. Session
identifiers, paths, prompts, response text and credentials are never logged.
"""

import argparse
import asyncio
import json
import os
import re
import secrets
import shutil
import signal
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from urllib.parse import urlparse

from probe_copilot_interactions import Recorder, approval_changes
from probe_openai_gate import ModelGate
from probe_safety import open_private_log, verified_node_root

MAX_LINE = 2 * 1024 * 1024
MAX_SESSIONS = 8
MAX_TEXT = 64 * 1024
MODEL = "gpt-6-luna"
MARKERS = ("ACP_SYNTHETIC_ALPHA_81F3", "ACP_SYNTHETIC_BETA_47C2")


class NoModelGate:
    """Synthetic local provider: answer model discovery but never infer."""

    def __init__(self, record):
        self.record = record
        self.path = secrets.token_urlsafe(24)
        self.key = secrets.token_urlsafe(24)
        self.model_attempts = 0
        self.lock = threading.Lock()
        gate = self

        class Server(ThreadingHTTPServer):
            def handle_error(self, request: object, client_address: object) -> None:
                del request, client_address

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                del format, args

            def respond(self, code, value):
                body = json.dumps(value, separators=(",", ":")).encode()
                self.send_response(code)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def do_GET(self):
                if self.headers.get("Authorization") != f"Bearer {gate.key}":
                    self.respond(403, {"error": "rejected"})
                    return
                prefix = f"/{gate.path}/v1/"
                if self.path == prefix + "models":
                    self.respond(
                        200,
                        {
                            "object": "list",
                            "data": [
                                {
                                    "id": MODEL,
                                    "object": "model",
                                    "created": 0,
                                    "owned_by": "synthetic",
                                }
                            ],
                        },
                    )
                elif self.path == prefix + "models/" + MODEL:
                    self.respond(
                        200,
                        {
                            "id": MODEL,
                            "object": "model",
                            "created": 0,
                            "owned_by": "synthetic",
                        },
                    )
                else:
                    self.respond(404, {"error": "unsupported"})

            def do_POST(self):
                with gate.lock:
                    gate.model_attempts += 1
                gate.record(event="model_request_blocked")
                self.respond(403, {"error": "model requests disabled for this probe"})

        self.server = Server(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def base_url(self):
        return f"http://127.0.0.1:{self.server.server_port}/{self.path}/v1"

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_args):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join()


class MultiClient:
    """One bounded reader correlates concurrent JSON-RPC responses and updates."""

    def __init__(self, process, record):
        self.process = process
        self.record = record
        self.pending = {}
        self.next_id = 0
        self.write_lock = asyncio.Lock()
        self.sessions = {}
        self.reader = asyncio.create_task(self.read_loop())

    def session(self, session_id):
        if not isinstance(session_id, str) or not session_id or len(session_id) > 256:
            raise RuntimeError("invalid session identity")
        if session_id not in self.sessions:
            if len(self.sessions) >= MAX_SESSIONS:
                raise RuntimeError("session count exceeded")
            self.sessions[session_id] = {
                "commands": set(),
                "commands_ready": asyncio.Event(),
                "text": "",
                "truncated": False,
                "updates": 0,
            }
        return self.sessions[session_id]

    async def send(self, value):
        data = json.dumps(value, separators=(",", ":")).encode() + b"\n"
        async with self.write_lock:
            self.process.stdin.write(data)
            await asyncio.wait_for(self.process.stdin.drain(), 3)

    async def request(self, method, params, timeout=25):
        self.next_id += 1
        request_id = self.next_id
        future = asyncio.get_running_loop().create_future()
        self.pending[request_id] = future
        try:
            await self.send(
                {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}
            )
            return await asyncio.wait_for(future, timeout)
        finally:
            self.pending.pop(request_id, None)

    def observe_update(
        self, session_id: str | None, update: dict[str, object], /
    ) -> None:
        """Optional bounded structural observation by a specific probe."""

    async def read_loop(self):
        try:
            while True:
                line = await self.process.stdout.readline()
                if not line or len(line) > MAX_LINE:
                    raise RuntimeError("ACP stream closed or exceeded limit")
                msg = json.loads(line)
                if not isinstance(msg, dict) or msg.get("jsonrpc") != "2.0":
                    raise RuntimeError("invalid ACP envelope")
                method = msg.get("method")
                if method == "session/update":
                    params = msg.get("params") or {}
                    if not isinstance(params, dict):
                        raise RuntimeError("invalid ACP update")
                    update = params.get("update") or {}
                    if not isinstance(update, dict):
                        raise RuntimeError("invalid ACP update")
                    session = self.session(params.get("sessionId"))
                    session["updates"] += 1
                    if session["updates"] > 5000:
                        raise RuntimeError("ACP update limit")
                    self.observe_update(params.get("sessionId"), update)
                    if update.get("sessionUpdate") == "available_commands_update":
                        commands = update.get("availableCommands")
                        if isinstance(commands, list):
                            session["commands"] = {
                                item.get("name", "").removeprefix("/")
                                for item in commands
                                if isinstance(item, dict)
                                and isinstance(item.get("name"), str)
                            }
                            session["commands_ready"].set()
                    content = update.get("content")
                    if (
                        update.get("sessionUpdate") == "agent_message_chunk"
                        and isinstance(content, dict)
                        and content.get("type") == "text"
                        and isinstance(content.get("text"), str)
                    ):
                        text = content["text"]
                        remaining = MAX_TEXT - len(session["text"])
                        session["text"] += text[:remaining]
                        session["truncated"] |= len(text) > remaining
                elif method is not None and "id" in msg:
                    # Never approve tools or supply external data in this probe.
                    self.record(
                        event="agent_request_cancelled",
                        kind="permission"
                        if method == "session/request_permission"
                        else "other",
                    )
                    if method == "session/request_permission":
                        await self.send(
                            {
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "result": {"outcome": {"outcome": "cancelled"}},
                            }
                        )
                    else:
                        await self.send(
                            {
                                "jsonrpc": "2.0",
                                "id": msg["id"],
                                "error": {"code": -32601, "message": "unsupported"},
                            }
                        )
                elif method is None and "id" in msg:
                    response_id = msg["id"]
                    if not isinstance(response_id, int) or isinstance(
                        response_id, bool
                    ):
                        raise RuntimeError("invalid ACP response identity")
                    if ("result" in msg) == ("error" in msg):
                        raise RuntimeError("invalid ACP response")
                    future = self.pending.get(response_id)
                    if future is not None and not future.done():
                        future.set_result(msg)
                # Other notifications do not affect the comparison.
        except (Exception, asyncio.CancelledError):
            for future in self.pending.values():
                if not future.done():
                    future.set_exception(RuntimeError("ACP reader stopped"))

    async def commands_ready(self, session_id):
        state = self.session(session_id)
        try:
            await asyncio.wait_for(state["commands_ready"].wait(), 3)
        except TimeoutError:
            pass
        return state["commands"]

    async def prompt_info(self, session_id, cwd, other_cwd):
        state = self.session(session_id)
        state["text"] = ""
        state["truncated"] = False
        result = await self.request(
            "session/prompt",
            {
                "sessionId": session_id,
                "prompt": [{"type": "text", "text": "/session info"}],
            },
            timeout=25,
        )
        text = state["text"]
        response = result.get("result")
        stop_reason = response.get("stopReason") if isinstance(response, dict) else None
        stop_reason = (
            stop_reason
            if stop_reason
            in {"end_turn", "max_tokens", "max_turn_requests", "refusal", "cancelled"}
            else "other_or_missing"
        )
        return {
            "success": stop_reason == "end_turn",
            "stop_reason": stop_reason,
            "text_received": bool(text),
            "truncated": state["truncated"],
            "own_cwd_mentioned": str(cwd) in text,
            "other_cwd_mentioned": str(other_cwd) in text,
            "own_session_id_mentioned": session_id in text,
        }

    async def prompt_marker(self, session_id, own, other):
        state = self.session(session_id)
        state["text"] = ""
        state["truncated"] = False
        answer = await self.request(
            "session/prompt",
            {
                "sessionId": session_id,
                "prompt": [
                    {
                        "type": "text",
                        "text": "What is the workspace marker specified in the project instructions? "
                        "Reply with only that marker. Do not read files, run commands, or use tools.",
                    }
                ],
            },
            timeout=50,
        )
        text = state["text"]
        response = answer.get("result")
        stop_reason = response.get("stopReason") if isinstance(response, dict) else None
        stop_reason = (
            stop_reason
            if stop_reason
            in {"end_turn", "max_tokens", "max_turn_requests", "refusal", "cancelled"}
            else "other_or_missing"
        )
        return {
            "success": stop_reason == "end_turn",
            "stop_reason": stop_reason,
            "text_received": bool(text),
            "truncated": state["truncated"],
            "own_marker_present": own in text,
            "other_marker_present": other in text,
            "exact_marker_after_trim": text.strip() == own,
        }

    async def stop(self):
        self.reader.cancel()
        await asyncio.gather(self.reader, return_exceptions=True)


async def spawn_sandbox(
    executable,
    node_root,
    directory,
    gate,
    key,
    git_directory=None,
    loopback_only=True,
    model=MODEL,
    context=None,
    cli_home=None,
):
    if model not in (None, MODEL) or context not in (None, "default", "long_context"):
        raise ValueError("unsupported synthetic launch settings")
    if not loopback_only:
        raise ValueError("probe sandbox requires loopback-only networking")
    node_root = verified_node_root(node_root)
    selected_cli_home = directory / "cli"
    if cli_home is not None:
        task_root = Path(directory).resolve(strict=True)
        selected_cli_home = Path(cli_home).resolve(strict=True)
        if (
            selected_cli_home == task_root
            or not selected_cli_home.is_relative_to(task_root)
            or not selected_cli_home.is_dir()
        ):
            raise ValueError(
                "probe CLI home must be a directory inside the temporary tree"
            )
    policy = (
        "(version 1)(allow default)"
        + (
            '(deny network-outbound)(allow network-outbound (remote ip "localhost:*"))'
            if loopback_only
            else ""
        )
        + '(deny file-write* (require-all (require-not (subpath (param "TASK_TEMP"))) '
        '(require-not (literal "/dev/null"))))'
        "(deny file-read-data (require-all "
        '(require-any (subpath "/Users")(subpath "/Volumes")(subpath "/private/var/folders")) '
        '(require-not (subpath (param "TASK_TEMP"))) '
        '(require-not (subpath (param "NODE_ROOT")))))'
    )
    env = {key: os.environ[key] for key in ("LANG", "LC_ALL") if key in os.environ}
    env.update(
        {
            "HOME": str(directory / "home"),
            "TMPDIR": str(directory),
            "COPILOT_HOME": str(selected_cli_home),
            "COPILOT_CACHE_HOME": str(directory / "cache"),
            "XDG_CACHE_HOME": str(directory / "cache"),
            "GH_PROMPT_DISABLED": "1",
            "GH_NO_UPDATE_NOTIFIER": "1",
            "NO_PROXY": "127.0.0.1,localhost",
            "no_proxy": "127.0.0.1,localhost",
            "COPILOT_PROVIDER_TYPE": "openai",
            "COPILOT_PROVIDER_WIRE_API": "responses",
            "COPILOT_PROVIDER_API_KEY": key,
            "OPENAI_API_KEY": key,
            "COPILOT_PROVIDER_BASE_URL": gate.base_url,
            "PATH": os.pathsep.join(
                [str(node_root / "bin"), "/opt/homebrew/bin", "/usr/bin", "/bin"]
            ),
        }
    )
    if git_directory:
        env["PATH"] = str(git_directory) + os.pathsep + env["PATH"]
    arguments = [executable, "--acp", "--stdio"]
    if model is not None:
        arguments.extend(["--model", model])
    if context is not None:
        arguments.extend(["--context", context])
    return await asyncio.create_subprocess_exec(
        "/usr/bin/sandbox-exec",
        "-p",
        policy,
        "-D",
        f"TASK_TEMP={directory}",
        "-D",
        f"NODE_ROOT={node_root}",
        *arguments,
        cwd=directory / "workspace",
        env=env,
        stdin=asyncio.subprocess.PIPE,
        stdout=asyncio.subprocess.PIPE,
        stderr=asyncio.subprocess.DEVNULL,
        limit=MAX_LINE + 1,
        start_new_session=True,
    )


def result(value):
    item = value.get("result")
    if not isinstance(item, dict):
        raise RuntimeError("ACP request failed")
    return item


def prepare_synthetic_repositories(directory, workspaces):
    # Use the actual Xcode Git binary; /usr/bin/git is a shim whose discovery
    # may need access denied by the isolated test policy.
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
    env = {
        "HOME": str(directory / "home"),
        "PATH": "/usr/bin:/bin",
        "LC_ALL": "C",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_TERMINAL_PROMPT": "0",
    }
    for index, cwd in enumerate(workspaces):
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
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            timeout=10,
            check=True,
        )
        (cwd / "AGENTS.md").write_text(
            f"The workspace marker for this synthetic project is {MARKERS[index]}. "
            "When asked for the workspace marker, respond with only that exact marker.\n",
            encoding="utf-8",
        )
    return git.parent


async def inspect(args, output):
    executable, node = shutil.which("copilot"), shutil.which("node")
    if sys.platform != "darwin" or not executable or not node:
        raise RuntimeError("macOS Copilot and Node are required")
    recorder = Recorder(output)
    recorder.record(
        event="probe_start",
        mode="bounded_model" if args.model_probes else "no_model",
        model_requests_permitted=2 if args.model_probes else 0,
        output="structural_metadata_only",
    )
    key = None
    if args.model_probes:
        key = os.environ.get("COPILOT_PROVIDER_API_KEY")
        provider_url = urlparse(os.environ.get("COPILOT_PROVIDER_BASE_URL", ""))
        if (
            not key
            or key != os.environ.get("OPENAI_API_KEY")
            or os.environ.get("COPILOT_PROVIDER_TYPE", "").lower() != "openai"
            or provider_url.scheme != "https"
            or provider_url.hostname != "api.openai.com"
        ):
            raise RuntimeError("official OpenAI provider is unavailable")
    with tempfile.TemporaryDirectory(prefix="acp-multiple-sessions-") as temporary:
        directory = Path(temporary).resolve()
        for name in ("home", "cli", "cache", "workspace", "workspace/a", "workspace/b"):
            (directory / name).mkdir()
        workspaces = [directory / "workspace" / "a", directory / "workspace" / "b"]
        git_directory = (
            prepare_synthetic_repositories(directory, workspaces)
            if args.model_probes
            else None
        )
        phase = [None]
        observations = []

        def observe(body, ordinal):
            index = phase[0]
            if index not in (0, 1):
                raise RuntimeError("model request outside a test turn")
            data = {
                "index": index + 1,
                "ordinal": ordinal,
                "own_marker_in_request": MARKERS[index].encode() in body,
                "other_marker_in_request": MARKERS[1 - index].encode() in body,
            }
            observations.append(data)
            recorder.record(event="model_input_markers", **data)

        gate_context = (
            ModelGate(
                MODEL,
                key,
                recorder.record,
                max_requests=2,
                observe_request=observe,
                isolate_client_key=True,
            )
            if args.model_probes
            else NoModelGate(recorder.record)
        )
        with gate_context as gate:
            process = await spawn_sandbox(
                executable,
                Path(node).resolve().parent.parent,
                directory,
                gate,
                gate.client_key if args.model_probes else gate.key,
                git_directory,
            )
            client = MultiClient(process, recorder.record)
            try:
                init = result(
                    await client.request(
                        "initialize",
                        {
                            "protocolVersion": 1,
                            "clientCapabilities": {},
                            "clientInfo": {
                                "name": "acp-local-ide-multi-probe",
                                "version": "0.1.0",
                            },
                        },
                    )
                )
                if init.get("protocolVersion") != 1:
                    raise RuntimeError("unsupported ACP version")
                agent_info = init.get("agentInfo") or {}
                version = (
                    agent_info.get("version") if isinstance(agent_info, dict) else None
                )
                version = (
                    version
                    if isinstance(version, str)
                    and re.fullmatch(r"[0-9.]{1,30}", version)
                    else "unavailable"
                )
                recorder.record(event="initialized", agent_version=version)
                capabilities = init.get("agentCapabilities") or {}
                sessions = []
                for index, cwd in enumerate(workspaces):
                    opened = result(
                        await client.request(
                            "session/new", {"cwd": str(cwd), "mcpServers": []}
                        )
                    )
                    session_id = opened.get("sessionId")
                    client.session(session_id)
                    if session_id in sessions:
                        raise RuntimeError("session identities are not distinct")
                    sessions.append(session_id)
                    configs = opened.get("configOptions", [])
                    for config_id, value in approval_changes(configs):
                        changed = result(
                            await client.request(
                                "session/set_config_option",
                                {
                                    "sessionId": session_id,
                                    "configId": config_id,
                                    "value": value,
                                },
                            )
                        )
                        configs = changed.get("configOptions", [])
                    if approval_changes(configs):
                        raise RuntimeError("manual approval not confirmed")
                    recorder.record(
                        event="session_opened",
                        index=index + 1,
                        manual_approval_confirmed=True,
                    )
                supported = [False, False]
                if args.model_probes:
                    for index in range(2):
                        phase[0] = index
                        before = gate.requests
                        data = await client.prompt_marker(
                            sessions[index], MARKERS[index], MARKERS[1 - index]
                        )
                        count = gate.requests - before
                        recorder.record(
                            event="model_turn",
                            index=index + 1,
                            model_requests=count,
                            **data,
                        )
                        if (
                            count != 1
                            or gate.last_error_status is not None
                            or not data["success"]
                        ):
                            raise RuntimeError(
                                "model turn unavailable or request count unexpected"
                            )
                    phase[0] = None
                else:
                    commands = [
                        await client.commands_ready(session_id)
                        for session_id in sessions
                    ]
                    supported = ["session" in available for available in commands]
                    recorder.record(
                        event="session_info_capability", both_advertised=all(supported)
                    )
                    if all(supported):
                        for index in range(2):
                            data = await client.prompt_info(
                                sessions[index],
                                workspaces[index],
                                workspaces[1 - index],
                            )
                            recorder.record(
                                event="sequential_session_info", index=index + 1, **data
                            )
                        first, second = await asyncio.gather(
                            client.prompt_info(
                                sessions[0], workspaces[0], workspaces[1]
                            ),
                            client.prompt_info(
                                sessions[1], workspaces[1], workspaces[0]
                            ),
                        )
                        recorder.record(
                            event="concurrent_session_info", first=first, second=second
                        )
                close = (capabilities.get("sessionCapabilities") or {}).get("close")
                if isinstance(close, dict):
                    closed = result(
                        await client.request(
                            "session/close", {"sessionId": sessions[0]}
                        )
                    )
                    recorder.record(
                        event="first_session_closed", success=isinstance(closed, dict)
                    )
                    if supported[1]:
                        data = await client.prompt_info(
                            sessions[1], workspaces[1], workspaces[0]
                        )
                        recorder.record(
                            event="second_session_after_first_closed", **data
                        )
                    result(
                        await client.request(
                            "session/close", {"sessionId": sessions[1]}
                        )
                    )
                else:
                    recorder.record(event="session_close_not_advertised")
                recorder.record(
                    event="probe_complete",
                    distinct_sessions=True,
                    model_attempts=gate.requests
                    if args.model_probes
                    else gate.model_attempts,
                    input_observations=len(observations),
                )
            finally:
                await client.stop()
                if process.returncode is None:
                    try:
                        os.killpg(process.pid, signal.SIGTERM)
                    except ProcessLookupError:
                        pass
                    try:
                        await asyncio.wait_for(process.wait(), 3)
                    except TimeoutError:
                        try:
                            os.killpg(process.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        await process.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, required=True, help="new metadata-only JSONL file"
    )
    parser.add_argument(
        "--model-probes",
        action="store_true",
        help="send at most two synthetic gpt-6-luna model requests using the configured OpenAI key",
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                asyncio.run(inspect(args, output))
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
    print("Probe finished; structural metadata only.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
