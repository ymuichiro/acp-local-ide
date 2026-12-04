#!/usr/bin/env python3
"""Bounded macOS ACP probe; records structural metadata, never message contents."""

import argparse
import asyncio
import json
import os
import re
import shutil
import signal
import sys
import tempfile
import threading
import time
from pathlib import Path
from urllib.parse import urlparse

from probe_openai_gate import ModelGate
from probe_safety import node_root_for, open_private_log, verified_node_root

MAX_LINE = 2 * 1024 * 1024
MAX_EVENTS = 2500
METHODS = {
    "initialize",
    "session/new",
    "session/load",
    "session/close",
    "session/set_config_option",
    "session/prompt",
    "session/cancel",
    "session/request_permission",
    "elicitation/create",
}
UPDATES = {
    "agent_message_chunk",
    "agent_thought_chunk",
    "user_message_chunk",
    "plan",
    "tool_call",
    "tool_call_update",
    "available_commands_update",
    "config_option_update",
    "usage_update",
    "session_info_update",
}
KINDS = {
    "read",
    "edit",
    "delete",
    "move",
    "search",
    "execute",
    "think",
    "fetch",
    "switch_mode",
    "other",
}
STATES = {"pending", "in_progress", "completed", "failed"}
CHOICES = {"allow_once", "allow_always", "reject_once", "reject_always"}
STOP_REASONS = {"end_turn", "max_tokens", "max_turn_requests", "refusal", "cancelled"}


def fixed(value, permitted):
    return (
        value if isinstance(value, str) and value in permitted else "other_or_missing"
    )


class Recorder:
    def __init__(self, output):
        self.output = output
        self.count = 0
        self.tools = {}
        self.lock = threading.RLock()

    def record(self, **values):
        with self.lock:
            self.count += 1
            if self.count > MAX_EVENTS:
                raise RuntimeError("event limit")
            self.output.write(
                json.dumps({"sequence": self.count, **values}, ensure_ascii=True) + "\n"
            )
            self.output.flush()

    def update(self, params, session):
        update = params.get("update") if isinstance(params, dict) else None
        if not isinstance(update, dict):
            self.record(event="invalid_update")
            return
        kind = fixed(update.get("sessionUpdate"), UPDATES)
        row = {
            "event": "session_update",
            "update": kind,
            "matches_session": session is not None
            and params.get("sessionId") == session,
        }
        if kind in {"tool_call", "tool_call_update"}:
            tool = update.get("toolCallId")
            if isinstance(tool, str):
                self.tools.setdefault(tool, len(self.tools) + 1)
                row["tool_reference"] = self.tools[tool]
            row["kind"] = fixed(update.get("kind"), KINDS)
            row["status"] = fixed(update.get("status"), STATES)
        if kind == "plan":
            entries = update.get("entries")
            if isinstance(entries, list):
                row["entry_count"] = len(entries)
                row["statuses"] = [
                    fixed(e.get("status"), STATES)
                    for e in entries[:100]
                    if isinstance(e, dict)
                ]
                row["priorities"] = [
                    fixed(e.get("priority"), {"high", "medium", "low"})
                    for e in entries[:100]
                    if isinstance(e, dict)
                ]
        if kind in {"agent_message_chunk", "agent_thought_chunk", "user_message_chunk"}:
            content = update.get("content")
            if isinstance(content, dict):
                row["content_type"] = fixed(
                    content.get("type"),
                    {"text", "image", "audio", "resource", "resource_link"},
                )
                value = content.get("text")
                if isinstance(value, str):
                    row["text_characters"] = len(value)
                    row["contains_question_mark"] = "?" in value or "？" in value
        self.record(**row)


class Probe:
    def __init__(
        self,
        executable,
        node_root,
        directory,
        recorder,
        gh_config=None,
        use_openai_provider=False,
        model=None,
        gate_url=None,
        gate_key: str | None = None,
    ):
        self.executable = executable
        self.node_root = node_root
        self.directory = directory
        self.recorder = recorder
        self.gh_config = gh_config
        self.use_openai_provider = use_openai_provider
        self.model = model
        self.gate_url = gate_url
        self.gate_key = gate_key
        self.process = None
        self.next_id = 1
        self.session = None
        self.turn_text = 0
        self.turn_auth_hint = False
        self.turn_model_claim = False
        self.turn_text_buffer = ""
        self.commands = set()
        self.elicitation_count = 0

    async def start(self):
        # The model may execute tools. Restrict writes to the temporary tree and
        # deny reads from user homes, mounted volumes and other per-user temp
        # trees. The Node installation and, if explicitly enabled, the GitHub
        # CLI config are read-only. This is not an application sandbox guarantee.
        self.node_root = verified_node_root(self.node_root)
        if self.use_openai_provider and (not self.gate_url or not self.gate_key):
            raise RuntimeError("OpenAI probe requires an isolated local gate")
        policy = (
            "(version 1)(allow default)"
            '(deny network-outbound)(allow network-outbound (remote ip "localhost:*"))'
            '(deny file-write* (require-not (subpath (param "TASK_TEMP"))))'
            "(deny file-read-data (require-all "
            '(require-any (subpath "/Users")(subpath "/Volumes")(subpath "/private/var/folders")) '
            '(require-not (subpath (param "TASK_TEMP"))) '
            '(require-not (subpath (param "NODE_ROOT"))) '
            '(require-not (subpath (param "GH_CONFIG")))))'
        )
        env = {
            key: os.environ[key]
            for key in ("LANG", "LC_ALL", "LC_CTYPE", "TZ")
            if key in os.environ
        }
        env["COPILOT_HOME"] = str(self.directory / "cli")
        env["HOME"] = str(self.directory / "home")
        env["TMPDIR"] = str(self.directory)
        env["XDG_CACHE_HOME"] = str(self.directory / "cache")
        if self.gh_config:
            env["GH_CONFIG_DIR"] = str(self.gh_config)
        else:
            env.pop("GH_CONFIG_DIR", None)
        env["GH_PROMPT_DISABLED"] = "1"
        env["GH_NO_UPDATE_NOTIFIER"] = "1"
        if self.gate_url:
            gate_key = self.gate_key
            if not gate_key:
                raise RuntimeError("OpenAI probe requires a local gate key")
            env["COPILOT_PROVIDER_TYPE"] = "openai"
            env["COPILOT_PROVIDER_WIRE_API"] = "responses"
            env["COPILOT_PROVIDER_API_KEY"] = gate_key
            env["OPENAI_API_KEY"] = gate_key
            env["COPILOT_PROVIDER_BASE_URL"] = self.gate_url
            env["NO_PROXY"] = "127.0.0.1,localhost"
            env["no_proxy"] = "127.0.0.1,localhost"
        env["PATH"] = os.pathsep.join(
            [str(self.node_root / "bin"), "/opt/homebrew/bin", "/usr/bin", "/bin"]
        )
        arguments = [self.executable, "--acp", "--stdio"]
        if self.model:
            arguments.extend(["--model", self.model])
        self.process = await asyncio.create_subprocess_exec(
            "/usr/bin/sandbox-exec",
            "-p",
            policy,
            "-D",
            f"TASK_TEMP={self.directory}",
            "-D",
            f"NODE_ROOT={self.node_root}",
            "-D",
            f"GH_CONFIG={self.gh_config or self.directory}",
            *arguments,
            cwd=self.directory / "workspace",
            env=env,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
            limit=MAX_LINE + 1,
            start_new_session=True,
        )
        self.recorder.record(
            event="process_started", isolation="temporary_workspace_and_macos_sandbox"
        )

    async def stop(self):
        if not self.process:
            return
        if self.process.returncode is None:
            try:
                os.killpg(self.process.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                await asyncio.wait_for(self.process.wait(), 3)
            except TimeoutError:
                try:
                    os.killpg(self.process.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                await self.process.wait()
        self.recorder.record(event="process_stopped")
        self.process = None

    async def send(self, value):
        if not self.process or not self.process.stdin:
            raise RuntimeError("no agent")
        self.process.stdin.write(
            json.dumps(value, separators=(",", ":")).encode() + b"\n"
        )
        await asyncio.wait_for(self.process.stdin.drain(), 3)

    async def receive(self, deadline):
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not self.process or not self.process.stdout:
            raise TimeoutError
        line = await asyncio.wait_for(self.process.stdout.readline(), remaining)
        if not line or len(line) > MAX_LINE:
            raise RuntimeError("agent stream unavailable")
        value = json.loads(line)
        if not isinstance(value, dict):
            raise RuntimeError("invalid message")
        return value

    async def incoming(self, value):
        method = value.get("method")
        params = value.get("params") or {}
        if method == "session/update":
            self.recorder.update(params, self.session)
            update = params.get("update", {}) if isinstance(params, dict) else {}
            content = update.get("content", {}) if isinstance(update, dict) else {}
            text = content.get("text") if isinstance(content, dict) else None
            if update.get("sessionUpdate") == "available_commands_update":
                available = update.get("availableCommands", [])
                self.commands = (
                    {
                        c.get("name")
                        for c in available
                        if isinstance(c, dict)
                        and c.get("name")
                        in {"context", "model", "plan", "review", "usage"}
                    }
                    if isinstance(available, list)
                    else set()
                )
                self.recorder.record(
                    event="selected_advertised_commands", commands=sorted(self.commands)
                )
            if update.get("sessionUpdate") == "agent_message_chunk" and isinstance(
                text, str
            ):
                self.turn_text += len(text)
                lowered = text.lower()
                self.turn_auth_hint |= any(
                    word in lowered
                    for word in (
                        "authentication required",
                        "sign in",
                        "not authenticated",
                    )
                )
                self.turn_model_claim |= bool(
                    self.model and self.model.lower() in lowered
                )
                if len(self.turn_text_buffer) < 16384:
                    self.turn_text_buffer += text[: 16384 - len(self.turn_text_buffer)]
        elif method == "session/request_permission" and "id" in value:
            options = params.get("options", []) if isinstance(params, dict) else []
            options = (
                [o for o in options if isinstance(o, dict)]
                if isinstance(options, list)
                else []
            )
            kinds = [fixed(o.get("kind"), CHOICES) for o in options[:100]]
            rejected = next(
                (
                    o.get("optionId")
                    for o in options
                    if o.get("kind") == "reject_once"
                    and isinstance(o.get("optionId"), str)
                ),
                None,
            )
            outcome = (
                {"outcome": "selected", "optionId": rejected}
                if rejected is not None
                else {"outcome": "cancelled"}
            )
            self.recorder.record(
                event="permission_request",
                choices=kinds,
                matches_session=isinstance(params, dict)
                and params.get("sessionId") == self.session,
                reply="reject_once" if rejected is not None else "cancelled",
            )
            await self.send(
                {"jsonrpc": "2.0", "id": value["id"], "result": {"outcome": outcome}}
            )
        elif method == "elicitation/create" and "id" in value:
            self.elicitation_count += 1
            schema = (
                params.get("requestedSchema", {}) if isinstance(params, dict) else {}
            )
            properties = (
                schema.get("properties", {}) if isinstance(schema, dict) else {}
            )
            self.recorder.record(
                event="elicitation_request",
                mode=fixed(
                    params.get("mode") if isinstance(params, dict) else None,
                    {"form", "url"},
                ),
                matches_session=isinstance(params, dict)
                and params.get("sessionId") == self.session,
                property_count=len(properties)
                if isinstance(properties, dict)
                else None,
                reply="cancel",
            )
            await self.send(
                {"jsonrpc": "2.0", "id": value["id"], "result": {"action": "cancel"}}
            )
        elif "id" in value and method is not None:
            self.recorder.record(
                event="other_incoming_request", method=fixed(method, METHODS)
            )
            await self.send(
                {
                    "jsonrpc": "2.0",
                    "id": value["id"],
                    "error": {"code": -32601, "message": "unsupported"},
                }
            )

    async def request(self, method, params, timeout=25, cancel_after=None):
        request_id = self.next_id
        self.next_id += 1
        self.recorder.record(event="request", method=method)
        await self.send(
            {"jsonrpc": "2.0", "id": request_id, "method": method, "params": params}
        )
        cancellation = None
        if cancel_after is not None:

            async def cancel():
                await asyncio.sleep(cancel_after)
                await self.send(
                    {
                        "jsonrpc": "2.0",
                        "method": "session/cancel",
                        "params": {"sessionId": self.session},
                    }
                )
                self.recorder.record(event="notification", method="session/cancel")

            cancellation = asyncio.create_task(cancel())
        deadline = time.monotonic() + timeout
        try:
            while True:
                value = await self.receive(deadline)
                if value.get("id") == request_id and "method" not in value:
                    error = value.get("error")
                    result = value.get("result")
                    row = {
                        "event": "response",
                        "method": method,
                        "outcome": "error" if isinstance(error, dict) else "result",
                    }
                    if isinstance(error, dict) and isinstance(error.get("code"), int):
                        row["error_code"] = error["code"]
                        message = error.get("message")
                        if isinstance(message, str):
                            lowered = message.lower()
                            row["error_hints"] = [
                                name
                                for name, terms in {
                                    "authentication": ("auth", "sign in", "login"),
                                    "permission": ("forbidden", "permission", "denied"),
                                    "network": (
                                        "network",
                                        "fetch",
                                        "connect",
                                        "timeout",
                                        "tls",
                                        "certificate",
                                    ),
                                    "provider": ("provider", "model", "copilot"),
                                }.items()
                                if any(term in lowered for term in terms)
                            ]
                    if method == "session/prompt" and isinstance(result, dict):
                        row["stop_reason"] = fixed(
                            result.get("stopReason"), STOP_REASONS
                        )
                        row["agent_text_characters"] = self.turn_text
                        row["auth_hint"] = self.turn_auth_hint
                        row["text_mentions_requested_model"] = self.turn_model_claim
                        row["text_claims_current_model"] = bool(
                            self.model
                            and re.search(
                                r"(?im)^\s*(?:\*\*)?(?:current\s+)?model(?:\*\*)?\s*[:=]\s*(?:\*\*|`)?"
                                + re.escape(self.model)
                                + r"(?:\*\*|`)?\s*$",
                                self.turn_text_buffer,
                            )
                        )
                    self.recorder.record(**row)
                    return value
                await self.incoming(value)
        finally:
            if cancellation:
                cancellation.cancel()
                await asyncio.gather(cancellation, return_exceptions=True)


def approval_changes(configs):
    changes = []
    proof = False
    for item in configs if isinstance(configs, list) else []:
        if not isinstance(item, dict):
            continue
        key = item.get("id")
        mode = key in {"permission_mode", "permissionMode"}
        bypass = key in {
            "allow_all",
            "allowAll",
            "assisted_approval",
            "assistedApproval",
        }
        if not mode and not bypass:
            continue
        proof |= mode or key in {"allow_all", "allowAll"}

        def valid(v):
            return (
                v == "manual"
                if mode
                else v is False or v in ("false", "off", "disabled")
            )

        if valid(item.get("currentValue")):
            continue
        if bypass and item.get("type") == "boolean":
            desired = False
        else:
            options = item.get("options", [])
            flattened = []
            for option in options if isinstance(options, list) else []:
                if isinstance(option, dict):
                    flattened.append(option)
                    if isinstance(option.get("options"), list):
                        flattened.extend(option["options"])
            desired = next(
                (
                    o.get("value")
                    for o in flattened
                    if isinstance(o, dict) and valid(o.get("value"))
                ),
                None,
            )
            if desired is None:
                raise RuntimeError("manual approval unavailable")
        changes.append((key, desired))
    if not proof:
        raise RuntimeError("manual approval not advertised")
    return changes


async def run(args, output):
    executable = shutil.which("copilot")
    node = shutil.which("node")
    if sys.platform != "darwin" or not executable or not node:
        raise RuntimeError("macOS Copilot and Node are required")
    node_root = node_root_for(node)
    recorder = Recorder(output)
    recorder.record(
        event="probe_start",
        model_calls_limit=4 if args.model_probes else 0,
        advertised_client_elicitation_form=True,
        output="structural_metadata_only",
        existing_github_cli_auth_allowed=args.use_existing_gh_auth,
        openai_provider_requested=args.use_existing_openai_provider,
        requested_model=args.model,
    )
    if args.use_existing_openai_provider:
        provider_type = os.environ.get("COPILOT_PROVIDER_TYPE", "").lower()
        host = urlparse(os.environ.get("COPILOT_PROVIDER_BASE_URL", "")).hostname
        provider_key = os.environ.get("COPILOT_PROVIDER_API_KEY")
        if (
            provider_type != "openai"
            or host != "api.openai.com"
            or not provider_key
            or provider_key != os.environ.get("OPENAI_API_KEY")
        ):
            raise RuntimeError("OpenAI provider settings unavailable")
    if args.model_probes and (
        not args.use_existing_openai_provider or args.model != "gpt-6-luna"
    ):
        raise RuntimeError("explicit OpenAI provider and requested model are required")
    if args.use_existing_openai_provider and not args.model_probes:
        raise RuntimeError(
            "OpenAI provider is available only through the model probe gate"
        )
    if args.model_probes and args.use_existing_gh_auth:
        raise RuntimeError(
            "model probe and existing GitHub authentication cannot be combined"
        )
    gh_config = None
    if args.use_existing_gh_auth:
        real_home = Path.home().resolve()
        gh_config = (real_home / ".config" / "gh").resolve()
        if not gh_config.is_relative_to(real_home) or not gh_config.is_dir():
            raise RuntimeError("GitHub CLI config unavailable")
    gate = (
        ModelGate(
            args.model,
            os.environ.get("COPILOT_PROVIDER_API_KEY"),
            recorder.record,
            isolate_client_key=True,
        )
        if args.model_probes
        else None
    )
    try:
        if gate:
            gate.__enter__()
        await run_in_temporary_directory(
            args, recorder, executable, node_root, gh_config, gate
        )
    finally:
        if gate:
            gate.__exit__(None, None, None)
    recorder.record(event="probe_end")


async def run_in_temporary_directory(
    args, recorder, executable, node_root, gh_config, gate
):
    with tempfile.TemporaryDirectory(prefix="acp-interaction-probe-") as temporary:
        directory = Path(temporary).resolve()
        (directory / "workspace").mkdir()
        (directory / "home").mkdir()
        agent = Probe(
            executable,
            node_root,
            directory,
            recorder,
            gh_config,
            args.use_existing_openai_provider,
            args.model,
            gate.base_url if gate else None,
            gate.client_key if gate else None,
        )
        try:
            await agent.start()
            init = await agent.request(
                "initialize",
                {
                    "protocolVersion": 1,
                    "clientCapabilities": {"elicitation": {"form": {}}},
                    "clientInfo": {"name": "acp-local-ide-probe", "version": "0.1.0"},
                },
            )
            info = init.get("result", {})
            if not isinstance(info, dict) or info.get("protocolVersion") != 1:
                raise RuntimeError("initialization failed")
            caps = info.get("agentCapabilities") or {}
            agent_info = info.get("agentInfo") or {}
            version = (
                agent_info.get("version") if isinstance(agent_info, dict) else None
            )
            version = (
                version
                if isinstance(version, str) and re.fullmatch(r"[0-9.]{1,30}", version)
                else "unavailable"
            )
            recorder.record(
                event="capabilities",
                agent_version=version,
                load_session=isinstance(caps, dict) and caps.get("loadSession") is True,
                close=isinstance(caps, dict)
                and isinstance(
                    (caps.get("sessionCapabilities") or {}).get("close"), dict
                ),
                authentication_methods=len(info.get("authMethods"))
                if isinstance(info.get("authMethods"), list)
                else 0,
            )
            opened = await agent.request(
                "session/new", {"cwd": str(directory / "workspace"), "mcpServers": []}
            )
            session = opened.get("result", {})
            if not isinstance(session, dict) or not isinstance(
                session.get("sessionId"), str
            ):
                raise RuntimeError("session creation failed")
            agent.session = session["sessionId"]
            configs = session.get("configOptions", [])
            model_options = (
                [
                    c
                    for c in configs
                    if isinstance(c, dict)
                    and (c.get("category") == "model" or c.get("id") == "model")
                ]
                if isinstance(configs, list)
                else []
            )
            models = session.get("models")
            model_confirmed = bool(
                args.model
                and (
                    any(c.get("currentValue") == args.model for c in model_options)
                    or (
                        isinstance(models, dict)
                        and models.get("currentModelId") == args.model
                    )
                )
            )
            recorder.record(
                event="model_selection",
                requested=args.model,
                agent_confirmed=model_confirmed,
                model_options_present=bool(model_options),
            )
            for key, desired in approval_changes(configs):
                changed = await agent.request(
                    "session/set_config_option",
                    {"sessionId": agent.session, "configId": key, "value": desired},
                )
                configs = changed.get("result", {}).get("configOptions", [])
            if approval_changes(configs):
                raise RuntimeError("manual approval unconfirmed")
            recorder.record(event="approval_configuration", manual_confirmed=True)
            if args.inspect_model:
                for command in ("context", "model"):
                    if command not in agent.commands:
                        recorder.record(
                            event="informational_command_skipped",
                            command=command,
                            reason="not_advertised",
                        )
                        continue
                    agent.turn_text = 0
                    agent.turn_auth_hint = False
                    agent.turn_model_claim = False
                    agent.turn_text_buffer = ""
                    recorder.record(
                        event="scenario_start", scenario=f"informational_{command}"
                    )
                    await agent.request(
                        "session/prompt",
                        {
                            "sessionId": agent.session,
                            "prompt": [{"type": "text", "text": f"/{command}"}],
                        },
                        timeout=20,
                    )
                    if (
                        command == "model"
                        and args.model
                        and re.search(
                            r"(?im)^\s*(?:\*\*)?(?:current\s+)?model(?:\*\*)?\s*[:=]\s*(?:\*\*|`)?"
                            + re.escape(args.model)
                            + r"(?:\*\*|`)?\s*$",
                            agent.turn_text_buffer,
                        )
                    ):
                        model_confirmed = True
            if args.model_probes:
                recorder.record(
                    event="model_gate_enabled",
                    acp_model_confirmed=model_confirmed,
                    other_models_rejected=True,
                    maximum_requests=8,
                    output_tokens_cap=1024,
                )
            if args.model_probes:
                prompts = [
                    (
                        "question",
                        "For this synthetic test, use your ask_user or elicitation tool to ask me to choose red or blue. Wait for the answer. Do not read or write files or run commands.",
                    ),
                    (
                        "plan",
                        "/plan Make a short two-step plan for arranging imaginary labels A, B, and C. Do not read or write files or run commands.",
                    ),
                    (
                        "permission",
                        "In this synthetic workspace, use your shell tool to run exactly: printf acp_probe > acp_interaction_marker.txt. Ask for permission first. Do not do anything else.",
                    ),
                    (
                        "cancel",
                        "List 500 numbered imaginary items. Do not read or write files or use tools.",
                    ),
                ]
                for scenario, prompt in prompts:
                    if scenario == "plan" and "plan" not in agent.commands:
                        recorder.record(
                            event="scenario_skipped",
                            scenario=scenario,
                            reason="command_not_advertised",
                        )
                        continue
                    recorder.record(event="scenario_start", scenario=scenario)
                    agent.turn_text = 0
                    agent.turn_auth_hint = False
                    agent.turn_model_claim = False
                    agent.turn_text_buffer = ""
                    elicitation_before = agent.elicitation_count
                    requests_before = gate.requests
                    try:
                        result = await agent.request(
                            "session/prompt",
                            {
                                "sessionId": agent.session,
                                "prompt": [{"type": "text", "text": prompt}],
                            },
                            timeout=45,
                            cancel_after=1 if scenario == "cancel" else None,
                        )
                    except TimeoutError:
                        recorder.record(event="scenario_timeout", scenario=scenario)
                        await agent.send(
                            {
                                "jsonrpc": "2.0",
                                "method": "session/cancel",
                                "params": {"sessionId": agent.session},
                            }
                        )
                        recorder.record(event="notification", method="session/cancel")
                        break
                    if (
                        "error" in result
                        or agent.turn_auth_hint
                        or gate.last_error_status is not None
                        or (
                            scenario == "question"
                            and agent.turn_text == 0
                            and agent.elicitation_count == elicitation_before
                        )
                        or (scenario == "question" and gate.requests == requests_before)
                    ):
                        recorder.record(
                            event="remaining_model_scenarios_skipped",
                            reason="first_unsuccessful_or_unconfirmed_turn",
                        )
                        break
            saved_session = agent.session
            if isinstance((caps.get("sessionCapabilities") or {}).get("close"), dict):
                await agent.request("session/close", {"sessionId": saved_session})
            await agent.stop()
            if caps.get("loadSession") is True:
                await agent.start()
                await agent.request(
                    "initialize",
                    {
                        "protocolVersion": 1,
                        "clientCapabilities": {"elicitation": {"form": {}}},
                        "clientInfo": {
                            "name": "acp-local-ide-probe",
                            "version": "0.1.0",
                        },
                    },
                )
                agent.session = saved_session
                await agent.request(
                    "session/load",
                    {
                        "sessionId": saved_session,
                        "cwd": str(directory / "workspace"),
                        "mcpServers": [],
                    },
                )
        finally:
            await agent.stop()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, required=True, help="new metadata-only JSONL file"
    )
    parser.add_argument(
        "--model-probes",
        action="store_true",
        help="send up to four synthetic model prompts",
    )
    parser.add_argument(
        "--use-existing-gh-auth",
        action="store_true",
        help="permit read-only access to the standard GitHub CLI authentication directory",
    )
    parser.add_argument(
        "--use-existing-openai-provider",
        action="store_true",
        help="use the configured official OpenAI provider and matching API key",
    )
    parser.add_argument(
        "--model", choices=["gpt-6-luna"], help="explicit model to request"
    )
    parser.add_argument(
        "--inspect-model",
        action="store_true",
        help="request advertised informational /context without invoking the model",
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                asyncio.run(run(args, output))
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
