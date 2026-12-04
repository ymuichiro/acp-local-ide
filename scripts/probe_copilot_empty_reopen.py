#!/usr/bin/env python3
"""Compare loading empty Copilot sessions with and without /session info.

Each case uses a separate temporary home and workspace, a loopback-only
synthetic provider that refuses inference, and a macOS sandbox. The log is
structural metadata only; no real sessions, credentials, paths or text.
"""

import argparse
import asyncio
import json
import os
import re
import shutil
import signal
import sys
import tempfile
from pathlib import Path

from probe_copilot_interactions import Recorder, approval_changes
from probe_copilot_multi_session import (
    MultiClient,
    NoModelGate,
    prepare_synthetic_repositories,
    result,
    spawn_sandbox,
)
from probe_safety import open_private_log


async def stop(process, client):
    await client.stop()
    if process.returncode is not None:
        return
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


async def init(client):
    value = result(
        await client.request(
            "initialize",
            {
                "protocolVersion": 1,
                "clientCapabilities": {},
                "clientInfo": {
                    "name": "acp-local-ide-empty-reopen-probe",
                    "version": "0.1.0",
                },
            },
        )
    )
    if value.get("protocolVersion") != 1:
        raise RuntimeError("unsupported ACP version")
    agent_info = value.get("agentInfo", {})
    version = agent_info.get("version") if isinstance(agent_info, dict) else None
    version = (
        version
        if isinstance(version, str) and re.fullmatch(r"\d+\.\d+\.\d+(?:-\d+)?", version)
        else None
    )
    return value.get("agentCapabilities") or {}, version


def storage_state(directory, session):
    if not isinstance(session, str) or not re.fullmatch(
        r"[A-Za-z0-9-]{1,128}", session
    ):
        raise RuntimeError("unexpected session identity")
    state = directory / "cli" / "session-state" / session
    events = state / "events.jsonl"
    return {
        "directory_exists": state.is_dir(),
        "events_exists": events.is_file(),
        "events_bytes": events.stat().st_size if events.is_file() else None,
    }


async def run_case(
    case, directory, executable, node_root, git_directory, gate, recorder
):
    process = await spawn_sandbox(
        executable,
        node_root,
        directory,
        gate,
        gate.key,
        git_directory,
        loopback_only=True,
    )
    client = MultiClient(process, recorder.record)
    workspace = directory / "workspace"
    try:
        capabilities, _ = await init(client)
        if not isinstance(
            (capabilities.get("sessionCapabilities") or {}).get("close"), dict
        ):
            raise RuntimeError("session close not advertised")
        opened = result(
            await client.request(
                "session/new", {"cwd": str(workspace), "mcpServers": []}
            )
        )
        session = opened.get("sessionId")
        client.session(session)
        configs = opened.get("configOptions", [])
        for config_id, desired in approval_changes(configs):
            changed = result(
                await client.request(
                    "session/set_config_option",
                    {"sessionId": session, "configId": config_id, "value": desired},
                )
            )
            configs = changed.get("configOptions", [])
        if approval_changes(configs):
            raise RuntimeError("manual approval unavailable")
        if case == "session_info":
            if "session" not in await client.commands_ready(session):
                raise RuntimeError("session info not advertised")
            observed = await client.prompt_info(
                session, workspace, directory / "other-workspace"
            )
            recorder.record(event="information_turn", **observed)
            if not (
                observed["success"]
                and observed["own_cwd_mentioned"]
                and observed["own_session_id_mentioned"]
            ):
                raise RuntimeError("session info failed")
        recorder.record(
            event="session_storage",
            case=case,
            stage="before_close",
            **storage_state(directory, session),
        )
        result(await client.request("session/close", {"sessionId": session}))
    finally:
        await stop(process, client)
    recorder.record(
        event="session_storage",
        case=case,
        stage="after_stop",
        **storage_state(directory, session),
    )

    process = await spawn_sandbox(
        executable,
        node_root,
        directory,
        gate,
        gate.key,
        git_directory,
        loopback_only=True,
    )
    client = MultiClient(process, recorder.record)
    try:
        capabilities, version = await init(client)
        if capabilities.get("loadSession") is not True:
            raise RuntimeError("session load not advertised")
        session_capabilities = capabilities.get("sessionCapabilities") or {}
        supports_resume = isinstance(session_capabilities.get("resume"), dict)
        if isinstance(session_capabilities.get("list"), dict):
            listed = result(
                await client.request("session/list", {"cwd": str(workspace)})
            )
            recorder.record(
                event="session_list",
                case=case,
                listed=any(
                    isinstance(item, dict) and item.get("sessionId") == session
                    for item in listed.get("sessions", [])
                ),
                next_page=bool(listed.get("nextCursor")),
            )
        loaded = await client.request(
            "session/load",
            {"sessionId": session, "cwd": str(workspace), "mcpServers": []},
        )
        successful = isinstance(loaded.get("result"), dict)
        code = (
            loaded.get("error", {}).get("code")
            if isinstance(loaded.get("error"), dict)
            else None
        )
        code = code if isinstance(code, int) and -99999 <= code <= 99999 else None
        recorder.record(
            event="case_result",
            case=case,
            version=version,
            resumed=successful,
            error_code=code,
            resume_advertised=supports_resume,
        )
        if successful and isinstance(
            (capabilities.get("sessionCapabilities") or {}).get("close"), dict
        ):
            result(await client.request("session/close", {"sessionId": session}))
        return successful
    finally:
        await stop(process, client)


async def run(output, cli=None):
    executable, node = (
        str(cli.resolve(strict=True)) if cli else shutil.which("copilot"),
        shutil.which("node"),
    )
    if sys.platform != "darwin" or not executable or not node:
        raise RuntimeError("macOS Copilot and Node are required")
    recorder = Recorder(output)
    recorder.record(
        event="probe_start", mode="empty_session_reopen", model_requests_permitted=0
    )
    with tempfile.TemporaryDirectory(prefix="acp-empty-reopen-") as temporary:
        root = Path(temporary).resolve()
        with NoModelGate(recorder.record) as gate:
            observed = []
            for case in ("empty", "session_info"):
                directory = root / case
                directory.mkdir()
                for name in ("home", "cli", "cache", "workspace"):
                    (directory / name).mkdir()
                git_directory = prepare_synthetic_repositories(
                    directory, [directory / "workspace"]
                )
                case_executable = (
                    shutil.copy2(executable, directory / "copilot")
                    if cli
                    else executable
                )
                observed.append(
                    await run_case(
                        case,
                        directory,
                        case_executable,
                        Path(node).resolve().parent.parent,
                        git_directory,
                        gate,
                        recorder,
                    )
                )
            recorder.record(
                event="probe_end",
                observation_complete=True,
                model_attempts=gate.model_attempts,
                resumed_cases=sum(observed),
            )
            return gate.model_attempts == 0


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, required=True, help="new metadata-only JSONL file"
    )
    parser.add_argument(
        "--cli",
        type=Path,
        help="explicit Copilot executable to compare without installing it",
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                success = asyncio.run(run(output, args.cli))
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
    print("Empty-session probe finished; structural metadata only.")
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
