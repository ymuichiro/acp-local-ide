#!/usr/bin/env python3
"""Compare isolated Copilot session persistence without any external model.

The synthetic provider returns one fixed text response and no tool call.
Each case has its own temporary home and Git
workspace. The macOS sandbox restricts network access to loopback. Only
bounded structural observations, never identifiers or message text, are saved.
"""

import argparse
import asyncio
import json
import shutil
import sys
import tempfile
from pathlib import Path

from probe_copilot_empty_reopen import init, stop
from probe_copilot_interactions import Recorder, approval_changes
from probe_copilot_multi_session import (
    MultiClient,
    prepare_synthetic_repositories,
    result,
    spawn_sandbox,
)
from probe_copilot_tool_provider import SyntheticProvider
from probe_safety import open_private_log


async def inspect_list(client, capabilities, workspace, session, stage, recorder):
    """Observe only the first page; absence is meaningful only if complete."""
    if not isinstance(
        (capabilities.get("sessionCapabilities") or {}).get("list"), dict
    ):
        recorder.record(event="session_list", stage=stage, advertised=False)
        return
    response = await client.request("session/list", {"cwd": str(workspace)})
    value = response.get("result")
    entries = value.get("sessions") if isinstance(value, dict) else None
    if not isinstance(entries, list) or len(entries) > 100:
        recorder.record(event="session_list", stage=stage, advertised=True, valid=False)
        return
    matching = [
        entry
        for entry in entries
        if isinstance(entry, dict) and entry.get("sessionId") == session
    ]
    cursor = value.get("nextCursor")
    recorder.record(
        event="session_list",
        stage=stage,
        advertised=True,
        valid=True,
        first_page_count=len(entries),
        first_page_contains_session=bool(matching),
        matching_cwd=all(entry.get("cwd") == str(workspace) for entry in matching)
        if matching
        else None,
        complete=cursor is None,
    )


async def run_case(case, directory, executable, node_root, git_directory, recorder):
    workspace = directory / "workspace"
    synthetic_turn = case.startswith("turn_")
    explicit_close = case.endswith("_close")
    # The provider writes no request data to the output. It has an internal
    # bound of one request and cannot forward any request to a real model.
    with SyntheticProvider(lambda **_row: None, text_only=True) as gate:
        process = await spawn_sandbox(
            executable,
            node_root,
            directory,
            gate,
            gate.key,
            git_directory,
            loopback_only=True,
        )
        client = MultiClient(process, lambda **_row: None)
        try:
            capabilities = await init(client)
            if capabilities.get("loadSession") is not True:
                raise RuntimeError("session load not advertised")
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
            state = client.session(session)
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
            if synthetic_turn:
                response = result(
                    await client.request(
                        "session/prompt",
                        {
                            "sessionId": session,
                            "prompt": [
                                {"type": "text", "text": "Synthetic persistence test."}
                            ],
                        },
                        timeout=40,
                    )
                )
                completed = response.get("stopReason") == "end_turn"
                expected_text = (
                    state["text"].strip() == "SYNTHETIC_DONE" and not state["truncated"]
                )
                recorder.record(
                    event="synthetic_turn",
                    case=case,
                    completed=completed,
                    expected_text=expected_text,
                    synthetic_provider_requests=gate.requests,
                )
                if not completed or not expected_text or gate.requests != 1:
                    raise RuntimeError("synthetic turn did not complete as expected")
            await inspect_list(
                client,
                capabilities,
                workspace,
                session,
                "before_close_or_disconnect",
                recorder,
            )
            if explicit_close:
                result(await client.request("session/close", {"sessionId": session}))
                await inspect_list(
                    client, capabilities, workspace, session, "after_close", recorder
                )
        finally:
            await stop(process, client)

        process = await spawn_sandbox(
            executable,
            node_root,
            directory,
            gate,
            gate.key,
            git_directory,
            loopback_only=True,
        )
        client = MultiClient(process, lambda **_row: None)
        try:
            capabilities = await init(client)
            await inspect_list(
                client, capabilities, workspace, session, "after_restart", recorder
            )
            loaded = await client.request(
                "session/load",
                {"sessionId": session, "cwd": str(workspace), "mcpServers": []},
            )
            resumed = isinstance(loaded.get("result"), dict)
            code = (
                loaded.get("error", {}).get("code")
                if isinstance(loaded.get("error"), dict)
                else None
            )
            code = (
                code
                if isinstance(code, int)
                and not isinstance(code, bool)
                and -99999 <= code <= 99999
                else None
            )
            recorder.record(
                event="case_result",
                case=case,
                resumed=resumed,
                error_code=code,
                synthetic_provider_requests=gate.requests,
            )
            if resumed and isinstance(
                (capabilities.get("sessionCapabilities") or {}).get("close"), dict
            ):
                result(await client.request("session/close", {"sessionId": session}))
        finally:
            await stop(process, client)


async def run(output):
    executable, node = shutil.which("copilot"), shutil.which("node")
    if sys.platform != "darwin" or not executable or not node:
        raise RuntimeError("macOS Copilot and Node are required")
    recorder = Recorder(output)
    recorder.record(
        event="probe_start",
        external_model_requests_permitted=0,
        cases=4,
        output="structural_metadata_only",
    )
    with tempfile.TemporaryDirectory(prefix="acp-session-persistence-") as temporary:
        root = Path(temporary).resolve()
        for case in (
            "empty_close",
            "empty_disconnect",
            "turn_close",
            "turn_disconnect",
        ):
            directory = root / case
            directory.mkdir()
            for name in ("home", "cli", "cache", "workspace"):
                (directory / name).mkdir()
            git_directory = prepare_synthetic_repositories(
                directory, [directory / "workspace"]
            )
            recorder.record(event="case_start", case=case)
            await run_case(
                case,
                directory,
                executable,
                Path(node).resolve().parent.parent,
                git_directory,
                recorder,
            )
        recorder.record(event="probe_end", observation_complete=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, required=True, help="new metadata-only JSONL file"
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                asyncio.run(run(output))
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
    print("Persistence probe finished; structural metadata only.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
