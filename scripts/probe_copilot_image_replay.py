#!/usr/bin/env python3
"""Inspect real Copilot CLI image replay using a local synthetic provider.

The sandbox permits only loopback network, the provider never forwards model
requests, and output contains only counts and booleans. No real keys or user
files are passed to the CLI.
"""

import argparse
import asyncio
import base64
import binascii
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

IMAGE = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVQIHWP4z8DwHwAFgAI/ScL1GQAAAABJRU5ErkJggg=="
IMAGE_BYTES = base64.b64decode(IMAGE, validate=True)
FIRST_PROMPT = "Synthetic image replay test."
FOLLOWUP_PROMPT = "Synthetic follow-up without an image."


def input_observation(body):
    """Return only structural facts about the bounded synthetic input."""
    value = body.get("input")
    serialized = json.dumps(value, separators=(",", ":"))
    image_blocks = 0
    exact_image_url_blocks = 0
    stack = [value]
    while stack:
        item = stack.pop()
        if isinstance(item, dict):
            if item.get("type") == "input_image":
                image_blocks += 1
                if item.get("image_url") == "data:image/png;base64," + IMAGE:
                    exact_image_url_blocks += 1
            stack.extend(item.values())
        elif isinstance(item, list):
            stack.extend(item)
    return {
        "exact_image_in_input": IMAGE in serialized,
        "first_prompt_in_input": FIRST_PROMPT in serialized,
        "followup_prompt_in_input": FOLLOWUP_PROMPT in serialized,
        "input_image_blocks": image_blocks,
        "exact_image_url_blocks": exact_image_url_blocks,
        "previous_response_id_present": bool(body.get("previous_response_id")),
    }


class ImageClient(MultiClient):
    def __init__(self, process, record):
        self.target = None
        self.capture_images = False
        self.image_observations = []
        super().__init__(process, record)

    def observe_update(
        self, session_id: str | None, update: dict[str, object], /
    ) -> None:
        content = update.get("content")
        if (
            not self.capture_images
            or not isinstance(content, dict)
            or content.get("type") != "image"
        ):
            return
        if len(self.image_observations) >= 8:
            raise RuntimeError("image observation limit")
        data = content.get("data")
        try:
            decoded = (
                base64.b64decode(data, validate=True)
                if isinstance(data, str) and len(data) <= 4096
                else None
            )
        except (ValueError, binascii.Error):
            decoded = None
        self.image_observations.append(
            {
                "same_session": session_id == self.target,
                "user_message": update.get("sessionUpdate") == "user_message_chunk",
                "mime_matches": content.get("mimeType") == "image/png",
                "bytes_match": decoded == IMAGE_BYTES,
            }
        )


async def run(output, observe_followup=False):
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
    with tempfile.TemporaryDirectory(prefix="acp-image-replay-") as temporary:
        directory = Path(temporary).resolve()
        for name in ("home", "cli", "cache", "workspace"):
            (directory / name).mkdir()
        workspace = directory / "workspace"
        git_directory = prepare_synthetic_repositories(directory, [workspace])
        requests = []

        def observe_request(body, _ordinal):
            requests.append(input_observation(body))

        with SyntheticProvider(
            lambda **_row: None,
            text_only=True,
            observe_request=observe_request,
            text_turns=2 if observe_followup else 1,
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
            client = ImageClient(process, lambda **_row: None)
            try:
                capabilities = await init(client)
                image_supported = (capabilities.get("promptCapabilities") or {}).get(
                    "image"
                ) is True
                load_supported = capabilities.get("loadSession") is True
                recorder.record(
                    event="capabilities",
                    image=image_supported,
                    load_session=load_supported,
                )
                if not image_supported or not load_supported:
                    raise RuntimeError("required capability not advertised")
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
                                {"type": "text", "text": FIRST_PROMPT},
                                {
                                    "type": "image",
                                    "mimeType": "image/png",
                                    "data": IMAGE,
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
                    provider_received_image=len(requests) == 1
                    and requests[0]["exact_image_in_input"],
                )
                if (
                    not completed
                    or not expected_text
                    or gate.requests != 1
                    or not requests[0]["exact_image_in_input"]
                ):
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
            client = ImageClient(process, lambda **_row: None)
            try:
                capabilities = await init(client)
                client.target = session
                client.capture_images = True
                loaded = await client.request(
                    "session/load",
                    {"sessionId": session, "cwd": str(workspace), "mcpServers": []},
                )
                resumed = isinstance(loaded.get("result"), dict)
                observations = client.image_observations
                exact = len(observations) == 1 and all(observations[0].values())
                recorder.record(
                    event="image_replay",
                    resumed=resumed,
                    image_blocks=len(observations),
                    exact_single_user_image=exact,
                    provider_requests=gate.requests,
                )
                success = resumed and gate.requests == 1
                if observe_followup and success:
                    client.capture_images = False
                    state = client.session(session)
                    state["text"] = ""
                    state["truncated"] = False
                    followup = result(
                        await client.request(
                            "session/prompt",
                            {
                                "sessionId": session,
                                "prompt": [{"type": "text", "text": FOLLOWUP_PROMPT}],
                            },
                            timeout=40,
                        )
                    )
                    completed = followup.get("stopReason") == "end_turn"
                    expected_text = (
                        state["text"].strip() == "SYNTHETIC_DONE"
                        and not state["truncated"]
                    )
                    if len(requests) != 2:
                        raise RuntimeError(
                            "follow-up request was not observed exactly once"
                        )
                    recorder.record(
                        event="followup_input",
                        completed=completed,
                        expected_text=expected_text,
                        **requests[1],
                    )
                    success = (
                        completed
                        and expected_text
                        and gate.requests == 2
                        and requests[1]["followup_prompt_in_input"]
                    )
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
    parser.add_argument(
        "--observe-followup",
        action="store_true",
        help="observe one further fixed text turn after restart",
    )
    args = parser.parse_args()
    try:
        with open_private_log(args.output) as output:
            try:
                success = asyncio.run(
                    run(output, observe_followup=args.observe_followup)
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
    print("Image replay probe finished; structural metadata only.")
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
