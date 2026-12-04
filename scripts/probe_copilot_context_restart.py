#!/usr/bin/env python3
"""Compare isolated real-CLI restarts with and without context/model flags.

Only fixed stages, booleans and exit codes are recorded. All workspaces,
homes and CLI data are temporary; the provider is synthetic and loopback-only.
No real model or account is contacted, and no session IDs or paths are logged.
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
    MODEL,
    MultiClient,
    prepare_synthetic_repositories,
    result,
    spawn_sandbox,
)
from probe_copilot_tool_provider import SyntheticProvider
from probe_safety import open_private_log


async def run_case(case, directory, executable, node_root, recorder):
    for name in ("home", "cli", "cache", "workspace"):
        (directory / name).mkdir()
    workspace = directory / "workspace"
    git_directory = prepare_synthetic_repositories(directory, [workspace])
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
            prompt = result(
                await client.request(
                    "session/prompt",
                    {
                        "sessionId": session,
                        "prompt": [
                            {
                                "type": "text",
                                "text": "Synthetic context restart fixture.",
                            }
                        ],
                    },
                    timeout=40,
                )
            )
            if (
                prompt.get("stopReason") != "end_turn"
                or state["text"].strip() != "SYNTHETIC_DONE"
                or gate.requests != 1
            ):
                raise RuntimeError("synthetic turn did not complete")
            result(await client.request("session/close", {"sessionId": session}))
        finally:
            await stop(process, client)

        model, context = case
        process = await spawn_sandbox(
            executable,
            node_root,
            directory,
            gate,
            gate.key,
            git_directory,
            loopback_only=True,
            model=model,
            context=context,
        )
        client = MultiClient(process, lambda **_row: None)
        stage = "initialize"
        try:
            capabilities = await init(client)
            stage = "load"
            loaded = await client.request(
                "session/load",
                {"sessionId": session, "cwd": str(workspace), "mcpServers": []},
            )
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
            if not isinstance(loaded.get("result"), dict):
                recorder.record(
                    event="case_result",
                    model_requested=model is not None,
                    context=context or "inherit",
                    stage=stage,
                    success=False,
                    error_code=code,
                    synthetic_requests=gate.requests,
                )
                return
            stage = "session_info"
            commands = await client.commands_ready(session)
            observed = (
                await client.prompt_info(
                    session, workspace, directory / "other-workspace"
                )
                if "session" in commands
                else None
            )
            success = bool(
                observed
                and observed["success"]
                and observed["own_cwd_mentioned"]
                and observed["own_session_id_mentioned"]
                and gate.requests == 1
            )
            recorder.record(
                event="case_result",
                model_requested=model is not None,
                context=context or "inherit",
                stage=stage,
                success=success,
                same_session_and_cwd=success,
                synthetic_requests=gate.requests,
            )
            if isinstance(
                (capabilities.get("sessionCapabilities") or {}).get("close"), dict
            ):
                result(await client.request("session/close", {"sessionId": session}))
        except (
            TimeoutError,
            RuntimeError,
            BrokenPipeError,
            ConnectionResetError,
        ) as error:
            if process.returncode is None:
                try:
                    await asyncio.wait_for(process.wait(), 1)
                except TimeoutError:
                    pass
            recorder.record(
                event="case_result",
                model_requested=model is not None,
                context=context or "inherit",
                stage=stage,
                success=False,
                error_type=type(error).__name__,
                process_exit=process.returncode,
                synthetic_requests=gate.requests,
            )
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
    cases = (
        (MODEL, None),
        (None, None),
        (MODEL, "long_context"),
        (None, "long_context"),
    )
    with tempfile.TemporaryDirectory(prefix="acp-context-restart-") as temporary:
        root = Path(temporary).resolve()
        for index, case in enumerate(cases):
            directory = root / str(index)
            directory.mkdir()
            await run_case(
                case,
                directory,
                executable,
                Path(node).resolve().parent.parent,
                recorder,
            )
    recorder.record(event="probe_end", observation_complete=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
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
    print("Context restart probe finished; structural metadata only.")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
