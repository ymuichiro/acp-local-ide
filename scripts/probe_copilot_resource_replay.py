#!/usr/bin/env python3
"""Inspect Copilot ACP resource-link replay using only a synthetic provider.

This is a bounded macOS diagnostic, not a model-quality test. It creates a
temporary workspace, supplies no real credentials, and records only fixed
counts and boolean observations. The sandbox permits loopback network only.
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

FILE_NAME = "synthetic-reference-91c7.txt"
FILE_CONTENT = "ACP_SYNTHETIC_FILE_CONTENT_53AA\n"
PROMPT = "Synthetic resource replay test."


class ResourceClient(MultiClient):
    def __init__(self, process):
        self.target = None
        self.uri = None
        self.capturing = False
        self.links = []
        self.embedded = 0
        self.user_text_has_filename = False
        super().__init__(process, lambda **_row: None)

    def observe_update(
        self, session_id: str | None, update: dict[str, object], /
    ) -> None:
        if (
            not self.capturing
            or session_id != self.target
            or update.get("sessionUpdate") != "user_message_chunk"
        ):
            return
        content = update.get("content")
        if not isinstance(content, dict):
            return
        kind = content.get("type")
        if kind == "resource_link":
            if len(self.links) >= 32:
                raise RuntimeError("resource-link observation limit")
            self.links.append(
                {
                    "uri_matches": content.get("uri") == self.uri,
                    "name_matches": content.get("name") == FILE_NAME,
                }
            )
        elif kind == "resource":
            self.embedded += 1
            if self.embedded > 32:
                raise RuntimeError("resource observation limit")
        elif kind == "text":
            value = content.get("text")
            if isinstance(value, str) and FILE_NAME in value:
                self.user_text_has_filename = True


async def run(output):
    executable, node = shutil.which("copilot"), shutil.which("node")
    if sys.platform != "darwin" or not executable or not node:
        raise RuntimeError("macOS Copilot and Node are required")
    recorder = Recorder(output)
    recorder.record(
        event="probe_start",
        external_model_requests_permitted=0,
        provider="local_synthetic",
        output="structural_metadata_only",
    )
    with tempfile.TemporaryDirectory(prefix="acp-resource-replay-") as temporary:
        directory = Path(temporary).resolve()
        for name in ("home", "cli", "cache", "workspace"):
            (directory / name).mkdir()
        workspace = directory / "workspace"
        git_directory = prepare_synthetic_repositories(directory, [workspace])
        resource = workspace / FILE_NAME
        resource.write_text(FILE_CONTENT, encoding="utf-8")
        uri = resource.as_uri()
        requests = []

        def observe_request(body, _ordinal):
            serialized = json.dumps(body.get("input"), separators=(",", ":"))
            requests.append(
                {
                    "filename_in_input": FILE_NAME in serialized,
                    "file_content_in_input": FILE_CONTENT.strip() in serialized,
                }
            )

        with SyntheticProvider(
            lambda **_row: None, text_only=True, observe_request=observe_request
        ) as gate:
            process = await spawn_sandbox(
                executable,
                Path(node).resolve().parent.parent,
                directory,
                gate,
                gate.key,
                git_directory,
                loopback_only=True,
            )
            client = ResourceClient(process)
            try:
                capabilities = await init(client)
                load_supported = capabilities.get("loadSession") is True
                recorder.record(event="capabilities", load_session=load_supported)
                if not load_supported:
                    raise RuntimeError("session load not advertised")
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
                            "prompt": [
                                {"type": "text", "text": PROMPT},
                                {
                                    "type": "resource_link",
                                    "uri": uri,
                                    "name": FILE_NAME,
                                },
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
                    completed=completed,
                    expected_text=expected_text,
                    provider_requests=gate.requests,
                    filename_in_input=len(requests) == 1
                    and requests[0]["filename_in_input"],
                    file_content_in_input=len(requests) == 1
                    and requests[0]["file_content_in_input"],
                )
                if not completed or not expected_text or gate.requests != 1:
                    raise RuntimeError("synthetic turn did not complete")
                if isinstance(
                    (capabilities.get("sessionCapabilities") or {}).get("close"), dict
                ):
                    result(
                        await client.request("session/close", {"sessionId": session})
                    )
            finally:
                await stop(process, client)

            process = await spawn_sandbox(
                executable,
                Path(node).resolve().parent.parent,
                directory,
                gate,
                gate.key,
                git_directory,
                loopback_only=True,
            )
            client = ResourceClient(process)
            try:
                capabilities = await init(client)
                client.target, client.uri, client.capturing = session, uri, True
                loaded = await client.request(
                    "session/load",
                    {"sessionId": session, "cwd": str(workspace), "mcpServers": []},
                )
                resumed = isinstance(loaded.get("result"), dict)
                exact = len(client.links) == 1 and all(client.links[0].values())
                recorder.record(
                    event="resource_replay",
                    resumed=resumed,
                    resource_links=len(client.links),
                    exact_single_link=exact,
                    embedded_resources=client.embedded,
                    scope="same_session_user_message_chunks",
                    filename_in_user_text=client.user_text_has_filename,
                    provider_requests=gate.requests,
                )
                success = resumed and gate.requests == 1
                if resumed and isinstance(
                    (capabilities.get("sessionCapabilities") or {}).get("close"), dict
                ):
                    result(
                        await client.request("session/close", {"sessionId": session})
                    )
                recorder.record(
                    event="probe_end",
                    observation_complete=success,
                    external_model_requests=0,
                )
                return success
            finally:
                await stop(process, client)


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
    print("Probe finished; structural metadata only.")
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
