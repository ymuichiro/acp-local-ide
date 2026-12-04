#!/usr/bin/env python3
"""Inspect real Copilot tool discovery using only a local synthetic provider.

Only structural metadata is recorded. The provider never forwards requests or
uses real credentials. In opt-in tool mode it returns a bounded fixed synthetic
tool call and follow-up. The separate text-only mode returns one fixed message
per request without a tool call, bounded to one or two requests. The macOS sandbox restricts access.
"""

import argparse
import asyncio
import json
import os
import re
import secrets
import shutil
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from probe_copilot_interactions import Probe, Recorder, approval_changes
from probe_copilot_multi_session import (
    MAX_LINE,
    MODEL,
    prepare_synthetic_repositories,
    result,
)
from probe_safety import node_root_for, open_private_log

NAME = re.compile(r"[A-Za-z_][A-Za-z0-9_]{0,63}\Z")
MAX_REQUEST_BYTES = 4 * 1024 * 1024
TOOL_COMMAND = "printf acp_probe > acp_interaction_marker.txt"
CRASH_TOOL_COMMAND = "printf started > acp_crash_started.txt; sleep 4; printf completed > acp_crash_done.txt"


class SyntheticProvider:
    """A bounded loopback-only provider; never contacts an upstream service."""

    def __init__(
        self,
        record,
        tool_call=False,
        second_session=False,
        crash_tool=False,
        text_only=False,
        observe_request=None,
        text_turns=1,
    ):
        if crash_tool and (not tool_call or second_session):
            raise ValueError("crash probe requires one fixed tool scenario")
        if text_only and (tool_call or second_session or crash_tool):
            raise ValueError(
                "text-only probe cannot request tools or multiple sessions"
            )
        if (
            type(text_turns) is not int
            or text_turns not in (1, 2)
            or (text_turns != 1 and not text_only)
        ):
            raise ValueError("only one or two bounded text-only turns are supported")
        self.record = record
        self.path = secrets.token_urlsafe(24)
        self.key = secrets.token_urlsafe(24)
        self.requests = 0
        self.tool_call = tool_call
        self.second_session = second_session
        self.crash_tool = crash_tool
        self.text_only = text_only
        self.text_turns = text_turns
        self.observe_request = observe_request
        self.lock = threading.Lock()
        gate = self

        class Server(ThreadingHTTPServer):
            def handle_error(self, request: object, client_address: object) -> None:
                del request, client_address

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, format: str, *args: object) -> None:
                del format, args

            def respond(self, status, value):
                body = json.dumps(value, separators=(",", ":")).encode()
                self.send_response(status)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def stream_response(self, ordinal):
                base = {
                    "id": f"resp_synthetic_{ordinal}",
                    "object": "response",
                    "created_at": 0,
                    "status": "in_progress",
                    "model": MODEL,
                    "output": [],
                    "error": None,
                    "incomplete_details": None,
                }
                if not gate.text_only and (
                    ordinal == 1 or (gate.second_session and ordinal == 3)
                ):
                    arguments = json.dumps(
                        {
                            "command": CRASH_TOOL_COMMAND
                            if gate.crash_tool
                            else TOOL_COMMAND,
                            "description": "Synthetic marker test",
                        },
                        separators=(",", ":"),
                    )
                    item = {
                        "id": "fc_synthetic",
                        "type": "function_call",
                        "call_id": "call_synthetic",
                        "name": "bash",
                        "arguments": arguments,
                        "status": "completed",
                    }
                    added = {**item, "arguments": "", "status": "in_progress"}
                    events = [
                        {
                            "type": "response.output_item.added",
                            "output_index": 0,
                            "item": added,
                        },
                        {
                            "type": "response.function_call_arguments.delta",
                            "item_id": item["id"],
                            "output_index": 0,
                            "delta": arguments,
                        },
                        {
                            "type": "response.function_call_arguments.done",
                            "item_id": item["id"],
                            "output_index": 0,
                            "arguments": arguments,
                        },
                        {
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": item,
                        },
                    ]
                else:
                    content = {
                        "type": "output_text",
                        "text": "SYNTHETIC_DONE",
                        "annotations": [],
                    }
                    item = {
                        "id": "msg_synthetic",
                        "type": "message",
                        "role": "assistant",
                        "status": "completed",
                        "content": [content],
                    }
                    events = [
                        {
                            "type": "response.output_item.added",
                            "output_index": 0,
                            "item": {**item, "status": "in_progress", "content": []},
                        },
                        {
                            "type": "response.content_part.added",
                            "item_id": item["id"],
                            "output_index": 0,
                            "content_index": 0,
                            "part": {**content, "text": ""},
                        },
                        {
                            "type": "response.output_text.delta",
                            "item_id": item["id"],
                            "output_index": 0,
                            "content_index": 0,
                            "delta": content["text"],
                        },
                        {
                            "type": "response.output_text.done",
                            "item_id": item["id"],
                            "output_index": 0,
                            "content_index": 0,
                            "text": content["text"],
                        },
                        {
                            "type": "response.content_part.done",
                            "item_id": item["id"],
                            "output_index": 0,
                            "content_index": 0,
                            "part": content,
                        },
                        {
                            "type": "response.output_item.done",
                            "output_index": 0,
                            "item": item,
                        },
                    ]
                completed = {
                    **base,
                    "status": "completed",
                    "output": [item],
                    "usage": {
                        "input_tokens": 1,
                        "output_tokens": 1,
                        "total_tokens": 2,
                        "input_tokens_details": {"cached_tokens": 0},
                        "output_tokens_details": {"reasoning_tokens": 0},
                    },
                }
                events = (
                    [
                        {"type": "response.created", "response": base},
                        {"type": "response.in_progress", "response": base},
                    ]
                    + events
                    + [{"type": "response.completed", "response": completed}]
                )
                frames = []
                for sequence, event in enumerate(events):
                    event = {**event, "sequence_number": sequence}
                    frames.append(
                        f"event: {event['type']}\ndata: {json.dumps(event, separators=(',', ':'))}\n\n"
                    )
                body = ("".join(frames) + "data: [DONE]\n\n").encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def authenticated(self):
                return self.headers.get("Authorization") == f"Bearer {gate.key}"

            def do_GET(self):
                if not self.authenticated():
                    self.respond(403, {"error": "rejected"})
                elif self.path == f"/{gate.path}/v1/models":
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
                elif self.path == f"/{gate.path}/v1/models/{MODEL}":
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
                if (
                    not self.authenticated()
                    or self.path != f"/{gate.path}/v1/responses"
                ):
                    self.respond(403, {"error": "rejected"})
                    return
                try:
                    length = int(self.headers.get("Content-Length", "0"))
                    if not 0 < length <= MAX_REQUEST_BYTES:
                        raise ValueError("invalid length")
                    value = json.loads(self.rfile.read(length))
                    if not isinstance(value, dict) or value.get("model") != MODEL:
                        raise ValueError("invalid model")
                    tools = value.get("tools", [])
                    if not isinstance(tools, list) or len(tools) > 256:
                        raise ValueError("invalid tools")
                    found = []
                    for tool in tools:
                        if not isinstance(tool, dict):
                            continue
                        name = tool.get("name")
                        if not isinstance(name, str) or not NAME.fullmatch(name):
                            continue
                        parameters = tool.get("parameters")
                        properties = (
                            parameters.get("properties", {})
                            if isinstance(parameters, dict)
                            else {}
                        )
                        keys = (
                            sorted(
                                key
                                for key in properties
                                if isinstance(key, str) and NAME.fullmatch(key)
                            )
                            if isinstance(properties, dict)
                            else []
                        )
                        found.append({"name": name, "parameter_names": keys[:64]})
                    with gate.lock:
                        gate.requests += 1
                        ordinal = gate.requests
                    maximum = (
                        gate.text_turns
                        if gate.text_only
                        else 4
                        if gate.second_session
                        else 2
                    )
                    if ordinal <= maximum:
                        if gate.observe_request is not None:
                            gate.observe_request(value, ordinal)
                        gate.record(
                            event="synthetic_provider_request",
                            ordinal=ordinal,
                            stream=value.get("stream") is True,
                            tool_count=len(found),
                            bash_with_command=any(
                                tool["name"] == "bash"
                                and "command" in tool["parameter_names"]
                                for tool in found
                            ),
                        )
                    if (
                        ordinal <= maximum
                        and value.get("stream") is True
                        and (
                            gate.text_only
                            or (
                                gate.tool_call
                                and any(
                                    tool["name"] == "bash"
                                    and "command" in tool["parameter_names"]
                                    for tool in found
                                )
                            )
                        )
                    ):
                        self.stream_response(ordinal)
                    else:
                        self.respond(
                            400,
                            {
                                "error": {
                                    "message": "synthetic request rejected",
                                    "type": "invalid_request_error",
                                }
                            },
                        )
                except (OSError, ValueError, TypeError, json.JSONDecodeError):
                    self.respond(400, {"error": "invalid request"})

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


class TrackingRecorder(Recorder):
    def __init__(self, output):
        super().__init__(output)
        self.permissions = []

    def record(self, **values):
        if values.get("event") == "permission_request":
            self.permissions.append(
                (values.get("matches_session"), values.get("reply"))
            )
        super().record(**values)


class InspectingProbe(Probe):
    async def incoming(self, value):
        if value.get("method") == "session/request_permission":
            params = value.get("params") or {}
            call = params.get("toolCall") if isinstance(params, dict) else None
            raw = call.get("rawInput") if isinstance(call, dict) else None
            known_fields = {
                "toolCallId",
                "title",
                "kind",
                "status",
                "content",
                "locations",
                "rawInput",
                "rawOutput",
            }
            self.recorder.record(
                event="permission_tool_shape",
                fields=sorted(key for key in call if key in known_fields)
                if isinstance(call, dict)
                else [],
                has_command=isinstance(raw, dict) and "command" in raw,
                exact_synthetic_command=isinstance(raw, dict)
                and raw.get("command")
                == "printf acp_probe > acp_interaction_marker.txt",
            )
        await super().incoming(value)


async def run(output, tool_call=False):
    executable, node = shutil.which("copilot"), shutil.which("node")
    if sys.platform != "darwin" or not executable or not node:
        raise RuntimeError("macOS Copilot and Node are required")
    recorder = TrackingRecorder(output)
    recorder.record(
        event="probe_start",
        mode="synthetic_tool_call" if tool_call else "synthetic_tool_discovery",
        real_model_requests_permitted=0,
    )
    with tempfile.TemporaryDirectory(prefix="acp-synthetic-tool-probe-") as temporary:
        directory = Path(temporary).resolve()
        for name in ("home", "cli", "cache", "workspace"):
            (directory / name).mkdir()
        git_directory = prepare_synthetic_repositories(
            directory, [directory / "workspace"]
        )
        node_root = node_root_for(node)
        policy = (
            "(version 1)(allow default)"
            '(deny network-outbound)(allow network-outbound (remote ip "localhost:*"))'
            '(deny file-write* (require-all (require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (literal "/dev/null"))))'
            "(deny file-read-data (require-all "
            '(require-any (subpath "/Users")(subpath "/Volumes")(subpath "/private/var/folders")) '
            '(require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (subpath (param "NODE_ROOT")))))'
        )
        with SyntheticProvider(recorder.record, tool_call=tool_call) as gate:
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
                            str(git_directory),
                            str(node_root / "bin"),
                            "/opt/homebrew/bin",
                            "/usr/bin",
                            "/bin",
                        ]
                    ),
                }
            )
            agent = InspectingProbe(
                executable, node_root, directory, recorder, model=MODEL
            )
            agent.process = await asyncio.create_subprocess_exec(
                "/usr/bin/sandbox-exec",
                "-p",
                policy,
                "-D",
                f"TASK_TEMP={directory}",
                "-D",
                f"NODE_ROOT={node_root}",
                executable,
                "--acp",
                "--stdio",
                "--model",
                MODEL,
                cwd=directory / "workspace",
                env=env,
                stdin=asyncio.subprocess.PIPE,
                stdout=asyncio.subprocess.PIPE,
                stderr=asyncio.subprocess.DEVNULL,
                limit=MAX_LINE + 1,
                start_new_session=True,
            )
            try:
                init = result(
                    await agent.request(
                        "initialize",
                        {
                            "protocolVersion": 1,
                            "clientCapabilities": {},
                            "clientInfo": {
                                "name": "acp-local-ide-synthetic-tool-probe",
                                "version": "0.1.0",
                            },
                        },
                    )
                )
                if init.get("protocolVersion") != 1:
                    raise RuntimeError("unsupported ACP version")
                opened = result(
                    await agent.request(
                        "session/new",
                        {"cwd": str(directory / "workspace"), "mcpServers": []},
                    )
                )
                agent.session = opened.get("sessionId")
                if not isinstance(agent.session, str) or not agent.session:
                    raise RuntimeError("session unavailable")
                configs = opened.get("configOptions", [])
                for key, desired in approval_changes(configs):
                    changed = result(
                        await agent.request(
                            "session/set_config_option",
                            {
                                "sessionId": agent.session,
                                "configId": key,
                                "value": desired,
                            },
                        )
                    )
                    configs = changed.get("configOptions", [])
                if approval_changes(configs):
                    raise RuntimeError("manual approval unavailable")
                await agent.request(
                    "session/prompt",
                    {
                        "sessionId": agent.session,
                        "prompt": [
                            {
                                "type": "text",
                                "text": "This is a synthetic test. Inspect the temporary workspace.",
                            }
                        ],
                    },
                    timeout=30,
                )
                marker_exists = (
                    directory / "workspace" / "acp_interaction_marker.txt"
                ).exists()
                permission_rejected = any(
                    matched and reply in {"reject_once", "cancelled"}
                    for matched, reply in recorder.permissions
                )
                success = (
                    (
                        bool(recorder.tools)
                        and permission_rejected
                        and not marker_exists
                        and 1 <= gate.requests <= 2
                    )
                    if tool_call
                    else gate.requests > 0
                )
                recorder.record(
                    event="probe_end",
                    success=success,
                    synthetic_requests=gate.requests,
                    tool_observed=bool(recorder.tools),
                    permission_rejected=permission_rejected,
                    marker_exists=marker_exists,
                )
                return success
            finally:
                await agent.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, required=True, help="new metadata-only JSONL file"
    )
    parser.add_argument(
        "--tool-call",
        action="store_true",
        help="return one fixed synthetic shell-tool call",
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                success = asyncio.run(run(output, tool_call=args.tool_call))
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
    print("Synthetic tool probe finished; structural metadata only.")
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
