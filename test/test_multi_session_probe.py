import asyncio
import json
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch
from urllib.error import HTTPError
from urllib.request import Request, urlopen

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
from probe_copilot_multi_session import MultiClient, NoModelGate, spawn_sandbox


class NoModelGateTests(unittest.TestCase):
    def test_discovery_is_local_and_every_model_post_is_rejected_without_recording_content(
        self,
    ):
        records = []
        with NoModelGate(lambda **row: records.append(row)) as gate:
            headers = {"Authorization": f"Bearer {gate.key}"}
            with urlopen(
                Request(gate.base_url + "/models", headers=headers), timeout=3
            ) as response:
                self.assertEqual(json.load(response)["data"][0]["id"], "gpt-6-luna")
            request = Request(
                gate.base_url + "/responses",
                data=b"private prompt",
                headers=headers,
                method="POST",
            )
            with self.assertRaises(HTTPError) as error:
                urlopen(request, timeout=3)
            self.assertEqual(error.exception.code, 403)
            self.assertEqual(gate.model_attempts, 1)
            self.assertNotIn("private prompt", json.dumps(records))
            self.assertNotIn(gate.key, json.dumps(records))


class MultiClientTests(unittest.IsolatedAsyncioTestCase):
    async def test_explicit_cli_home_stays_inside_probe_tree(self):
        with (
            tempfile.TemporaryDirectory() as temp,
            tempfile.TemporaryDirectory() as outside,
        ):
            root = Path(temp)
            safe = root / "restored-cli"
            safe.mkdir()
            link = root / "escaped-cli"
            link.symlink_to(outside, target_is_directory=True)
            gate = SimpleNamespace(base_url="http://127.0.0.1:1/synthetic/v1")
            with (
                patch(
                    "probe_copilot_multi_session.verified_node_root",
                    return_value=Path("/node"),
                ),
                patch(
                    "probe_copilot_multi_session.asyncio.create_subprocess_exec",
                    new_callable=AsyncMock,
                ) as spawn,
            ):
                await spawn_sandbox(
                    "cli", Path("/node"), root, gate, "fake-key", cli_home=safe
                )
                call = spawn.await_args
                assert call is not None
                self.assertEqual(
                    call.kwargs["env"]["COPILOT_HOME"], str(safe.resolve())
                )
                for unsafe in (Path(outside), link, root):
                    with self.assertRaises(ValueError):
                        await spawn_sandbox(
                            "cli",
                            Path("/node"),
                            root,
                            gate,
                            "fake-key",
                            cli_home=unsafe,
                        )
                self.assertEqual(spawn.await_count, 1)

    async def test_concurrent_replies_and_updates_keep_session_identity(self):
        fake = r"""
import json, sys
pending = []
for line in sys.stdin:
    msg = json.loads(line)
    if msg.get("method") != "session/prompt": continue
    pending.append(msg)
    if len(pending) < 2: continue
    for req in reversed(pending):
        sid = req["params"]["sessionId"]
        cwd = "/synthetic/alpha" if sid == "session-A" else "/synthetic/beta"
        print(json.dumps({"jsonrpc":"2.0", "method":"session/update", "params":{
            "sessionId":sid, "update":{"sessionUpdate":"agent_message_chunk", "content":{"type":"text", "text":cwd + " " + sid}}}}), flush=True)
        print(json.dumps({"jsonrpc":"2.0", "id":req["id"], "result":{"stopReason":"end_turn"}}), flush=True)
    pending = []
"""
        process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-u",
            "-c",
            fake,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
        )
        records = []
        client = MultiClient(process, lambda **row: records.append(row))
        try:
            first, second = await asyncio.gather(
                client.prompt_info(
                    "session-A", Path("/synthetic/alpha"), Path("/synthetic/beta")
                ),
                client.prompt_info(
                    "session-B", Path("/synthetic/beta"), Path("/synthetic/alpha")
                ),
            )
            for observed in (first, second):
                self.assertTrue(observed["success"] and observed["own_cwd_mentioned"])
                self.assertTrue(observed["own_session_id_mentioned"])
                self.assertFalse(
                    observed["other_cwd_mentioned"] or observed["truncated"]
                )
            self.assertNotIn("session-A", json.dumps(records))
            self.assertNotIn("/synthetic/alpha", json.dumps(records))
        finally:
            await client.stop()
            if process.stdin is not None:
                process.stdin.close()
            await process.wait()

    async def test_cancelled_turn_is_not_reported_as_success_even_with_matching_text(
        self,
    ):
        fake = r"""
import json, sys
for line in sys.stdin:
    req = json.loads(line)
    if req.get("method") != "session/prompt": continue
    sid = req["params"]["sessionId"]
    print(json.dumps({"jsonrpc":"2.0", "method":"session/update", "params":{
        "sessionId":sid, "update":{"sessionUpdate":"agent_message_chunk", "content":{"type":"text", "text":"own-marker"}}}}), flush=True)
    print(json.dumps({"jsonrpc":"2.0", "id":req["id"], "result":{"stopReason":"cancelled"}}), flush=True)
"""
        process = await asyncio.create_subprocess_exec(
            sys.executable,
            "-u",
            "-c",
            fake,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
        )
        client = MultiClient(process, lambda **_row: None)
        try:
            observed = await client.prompt_marker(
                "session-A", "own-marker", "other-marker"
            )
            self.assertTrue(
                observed["own_marker_present"] and observed["exact_marker_after_trim"]
            )
            self.assertFalse(observed["success"])
            self.assertEqual(observed["stop_reason"], "cancelled")
        finally:
            await client.stop()
            if process.stdin is not None:
                process.stdin.close()
            await process.wait()


if __name__ == "__main__":
    unittest.main()
