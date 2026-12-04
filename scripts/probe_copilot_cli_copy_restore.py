#!/usr/bin/env python3
"""Copy a stopped, synthetic Copilot CLI home and resume from the copy.

The real CLI runs in a temporary macOS sandbox with a loopback-only synthetic
provider. No external model, actual CLI home, credentials, or user session is
used. The log contains fixed stage names and booleans, never contents or paths.
"""

import argparse
import asyncio
import hashlib
import json
import re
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
from probe_safety import node_root_for, open_private_log

FIRST_MESSAGE = "Synthetic CLI copy restore marker F28C47."
SECOND_MESSAGE = "Continue the synthetic copy restore test."
ASSISTANT_MESSAGE = "SYNTHETIC_DONE"


def tree_digest(root):
    """Compare only bounded, regular synthetic files while processes are stopped."""
    entries = {}
    for item in root.rglob("*"):
        if item.is_symlink():
            raise RuntimeError("unexpected link in temporary CLI data")
        if item.is_dir():
            continue
        if (
            not item.is_file()
            or item.stat().st_size > 32 * 1024 * 1024
            or len(entries) >= 5000
        ):
            raise RuntimeError("unexpected temporary CLI data")
        entries[item.relative_to(root).as_posix()] = hashlib.sha256(
            item.read_bytes()
        ).hexdigest()
    return entries


class ReplayClient(MultiClient):
    def __init__(self, process, record):
        self.replayed_user = ""
        self.replayed_agent = ""
        super().__init__(process, record)

    def observe_update(
        self, _session_id: str | None, update: dict[str, object], /
    ) -> None:
        content = update.get("content")
        if not isinstance(content, dict) or content.get("type") != "text":
            return
        text = content.get("text")
        if not isinstance(text, str):
            return
        if update.get("sessionUpdate") == "user_message_chunk":
            self.replayed_user = (self.replayed_user + text)[:65536]
        elif update.get("sessionUpdate") == "agent_message_chunk":
            self.replayed_agent = (self.replayed_agent + text)[:65536]


async def run(output):
    executable, node = shutil.which("copilot"), shutil.which("node")
    if sys.platform != "darwin" or not executable or not node:
        raise RuntimeError("macOS Copilot and Node are required")
    recorder = Recorder(output)
    recorder.record(
        event="probe_start",
        external_model_requests_permitted=0,
        source="isolated synthetic CLI session",
        output="structural_metadata_only",
    )
    with tempfile.TemporaryDirectory(prefix="acp-cli-copy-restore-") as temporary:
        directory = Path(temporary).resolve()
        for name in ("home", "cli", "cache", "workspace"):
            (directory / name).mkdir()
        workspace = directory / "workspace"
        git_directory = prepare_synthetic_repositories(directory, [workspace])
        node_root = node_root_for(node)
        observed_inputs = {}

        def observe_request(body, ordinal):
            encoded = json.dumps(body, ensure_ascii=True, separators=(",", ":"))
            observed_inputs[ordinal] = {
                "original_user_present": FIRST_MESSAGE in encoded,
                "original_assistant_present": ASSISTANT_MESSAGE in encoded,
                "follow_up_present": SECOND_MESSAGE in encoded,
            }

        with SyntheticProvider(
            recorder.record,
            text_only=True,
            text_turns=2,
            observe_request=observe_request,
        ) as gate:
            process = await spawn_sandbox(
                executable, node_root, directory, gate, gate.key, git_directory
            )
            client = MultiClient(process, recorder.record)
            try:
                capabilities = await init(client)
                if capabilities.get("loadSession") is not True or not isinstance(
                    (capabilities.get("sessionCapabilities") or {}).get("close"), dict
                ):
                    raise RuntimeError("required session capabilities unavailable")
                opened = result(
                    await client.request(
                        "session/new", {"cwd": str(workspace), "mcpServers": []}
                    )
                )
                session = opened.get("sessionId")
                if not isinstance(session, str) or not re.fullmatch(
                    r"[\w-]{1,128}", session
                ):
                    raise RuntimeError("invalid synthetic session identity")
                state = client.session(session)
                configs = opened.get("configOptions", [])
                for config_id, desired in approval_changes(configs):
                    changed = result(
                        await client.request(
                            "session/set_config_option",
                            {
                                "sessionId": session,
                                "configId": config_id,
                                "value": desired,
                            },
                        )
                    )
                    configs = changed.get("configOptions", [])
                if approval_changes(configs):
                    raise RuntimeError("manual approval unavailable")
                response = result(
                    await client.request(
                        "session/prompt",
                        {
                            "sessionId": session,
                            "prompt": [{"type": "text", "text": FIRST_MESSAGE}],
                        },
                        timeout=40,
                    )
                )
                if (
                    response.get("stopReason") != "end_turn"
                    or state["text"].strip() != ASSISTANT_MESSAGE
                    or state["truncated"]
                    or gate.requests != 1
                ):
                    raise RuntimeError("initial synthetic turn failed")
                result(await client.request("session/close", {"sessionId": session}))
                recorder.record(
                    event="initial_session_closed", synthetic_requests=gate.requests
                )
            finally:
                await stop(process, client)

            source = directory / "cli"
            backup = directory / "cli-backup"
            restored = directory / "cli-restored"
            event_log = source / "session-state" / session / "events.jsonl"
            if not event_log.is_file() or event_log.is_symlink():
                raise RuntimeError("synthetic session file missing")
            source_digest = tree_digest(source)
            shutil.copytree(source, backup)
            shutil.copytree(backup, restored)
            if source_digest != tree_digest(backup) or source_digest != tree_digest(
                restored
            ):
                raise RuntimeError("CLI copies do not match the stopped source")
            recorder.record(
                event="cli_data_copied",
                different_directories=True,
                session_file_present=True,
                contents_match=True,
            )

            process = await spawn_sandbox(
                executable,
                node_root,
                directory,
                gate,
                gate.key,
                git_directory,
                cli_home=restored,
            )
            client = ReplayClient(process, recorder.record)
            try:
                capabilities = await init(client)
                if capabilities.get("loadSession") is not True:
                    raise RuntimeError("session load unavailable after copying")
                client.session(session)
                result(
                    await client.request(
                        "session/load",
                        {"sessionId": session, "cwd": str(workspace), "mcpServers": []},
                    )
                )
                replay_user = FIRST_MESSAGE in client.replayed_user
                replay_agent = ASSISTANT_MESSAGE in client.replayed_agent
                recorder.record(
                    event="restored_session_loaded",
                    prior_user_replayed=replay_user,
                    prior_assistant_replayed=replay_agent,
                )
                if not replay_user or not replay_agent:
                    raise RuntimeError("restored replay incomplete")
                state = client.session(session)
                state["text"] = ""
                state["truncated"] = False
                response = result(
                    await client.request(
                        "session/prompt",
                        {
                            "sessionId": session,
                            "prompt": [{"type": "text", "text": SECOND_MESSAGE}],
                        },
                        timeout=40,
                    )
                )
                input_checks = observed_inputs.get(2, {})
                completed = (
                    response.get("stopReason") == "end_turn"
                    and state["text"].strip() == ASSISTANT_MESSAGE
                    and not state["truncated"]
                )
                recorder.record(
                    event="restored_follow_up",
                    completed=completed,
                    synthetic_requests=gate.requests,
                    **input_checks,
                )
                if (
                    not completed
                    or gate.requests != 2
                    or not all(input_checks.values())
                    or len(input_checks) != 3
                ):
                    raise RuntimeError("restored synthetic follow-up failed")
                result(await client.request("session/close", {"sessionId": session}))
            finally:
                await stop(process, client)

            preserved = source_digest == tree_digest(source) == tree_digest(backup)
            recorder.record(
                event="probe_end",
                success=preserved,
                source_and_backup_preserved=preserved,
                synthetic_provider_requests=gate.requests,
                external_model_requests=0,
            )
            return preserved


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output", type=Path, required=True, help="new metadata-only JSONL file"
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                success = asyncio.run(run(output))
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
    print("CLI copy-restore probe finished; structural metadata only.")
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
