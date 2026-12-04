import importlib.util
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock
from urllib.error import HTTPError
from urllib.request import Request, urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "scripts"))
spec = importlib.util.spec_from_file_location(
    "copilot_interaction_probe",
    Path(__file__).resolve().parents[1] / "scripts/probe_copilot_interactions.py",
)
if spec is None or spec.loader is None:
    raise ImportError("Could not load the test module")
probe = importlib.util.module_from_spec(spec)
spec.loader.exec_module(probe)
import probe_openai_gate as gate_module
from probe_copilot_multi_session import spawn_sandbox
from probe_copilot_tool_provider import InspectingProbe
from probe_safety import node_root_for, open_private_log, verified_node_root


class ProbeTests(unittest.IsolatedAsyncioTestCase):
    async def test_child_receives_only_gate_key_and_no_unrelated_credentials(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            root = Path(temp) / "runtime"
            root.mkdir()
            output = io.StringIO()
            agent = probe.Probe(
                "cli",
                root,
                Path(temp),
                probe.Recorder(output),
                use_openai_provider=True,
                gate_url="http://127.0.0.1:1234/gate/v1",
                gate_key="LOCAL_FAKE_KEY",
            )
            environment = {
                "GH_TOKEN": "GH_FAKE_SECRET",
                "GITHUB_TOKEN": "GH_FAKE_SECRET",
                "OPENAI_API_KEY": "UPSTREAM_FAKE_SECRET",
                "COPILOT_PROVIDER_API_KEY": "UPSTREAM_FAKE_SECRET",
                "UNRELATED_SECRET": "OTHER_FAKE_SECRET",
            }
            with (
                mock.patch.dict(os.environ, environment),
                mock.patch.object(
                    probe.asyncio, "create_subprocess_exec", new_callable=mock.AsyncMock
                ) as spawn,
            ):
                await agent.start()
            env = spawn.call_args.kwargs["env"]
            self.assertEqual(env["OPENAI_API_KEY"], "LOCAL_FAKE_KEY")
            self.assertEqual(env["COPILOT_PROVIDER_API_KEY"], "LOCAL_FAKE_KEY")
            self.assertNotIn("GH_TOKEN", env)
            self.assertNotIn("GITHUB_TOKEN", env)
            self.assertNotIn("UNRELATED_SECRET", env)
            self.assertNotIn("UPSTREAM_FAKE_SECRET", str(env))
            self.assertIn("deny network-outbound", spawn.call_args.args[2])
            no_model = probe.Probe(
                "cli", root, Path(temp), probe.Recorder(io.StringIO())
            )
            with mock.patch.object(
                probe.asyncio, "create_subprocess_exec", new_callable=mock.AsyncMock
            ) as spawn:
                await no_model.start()
            self.assertIn("deny network-outbound", spawn.call_args.args[2])
            self.assertNotIn("OPENAI_API_KEY", spawn.call_args.kwargs["env"])

    async def test_multi_session_sandbox_defaults_to_loopback_only(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            root = Path(temp) / "runtime"
            root.mkdir()
            gate = type("Gate", (), {"base_url": "http://127.0.0.1:1234/gate/v1"})()
            with mock.patch.object(
                probe.asyncio, "create_subprocess_exec", new_callable=mock.AsyncMock
            ) as spawn:
                await spawn_sandbox("cli", root, Path(temp), gate, "LOCAL_FAKE_KEY")
            self.assertIn("deny network-outbound", spawn.call_args.args[2])
            self.assertEqual(
                spawn.call_args.kwargs["env"]["OPENAI_API_KEY"], "LOCAL_FAKE_KEY"
            )
            with self.assertRaises(ValueError):
                await spawn_sandbox(
                    "cli", root, Path(temp), gate, "unused", loopback_only=False
                )

    async def test_permission_shape_does_not_log_unknown_agent_fields(self):
        output = io.StringIO()
        agent = InspectingProbe(
            "cli", Path("/tmp"), Path("/tmp"), probe.Recorder(output)
        )
        agent.session = "session"
        agent.send = mock.AsyncMock()
        await agent.incoming(
            {
                "id": 1,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "session",
                    "toolCall": {
                        "SECRET_FIELD": True,
                        "rawInput": {"SECRET_ARGUMENT": "anything"},
                    },
                    "options": [],
                },
            }
        )
        self.assertNotIn("SECRET", output.getvalue())
        self.assertIn("rawInput", output.getvalue())

    async def test_sensitive_fields_are_not_written_and_questions_are_cancelled(self):
        output = io.StringIO()
        recorder = probe.Recorder(output)
        session = "SECRET_SESSION"
        recorder.update(
            {
                "sessionId": session,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "SECRET_RESPONSE?"},
                },
            },
            session,
        )
        recorder.update(
            {
                "sessionId": session,
                "update": {
                    "sessionUpdate": "tool_call",
                    "toolCallId": "SECRET_TOOL",
                    "title": "SECRET_TITLE",
                    "kind": "execute",
                    "rawInput": "SECRET_INPUT",
                },
            },
            session,
        )
        agent = probe.Probe("cli", Path("/tmp"), Path("/tmp"), recorder)
        agent.session = session
        sent = []

        async def collect(message):
            sent.append(message)

        agent.send = collect
        await agent.incoming(
            {
                "id": 1,
                "method": "session/request_permission",
                "params": {
                    "sessionId": session,
                    "options": [{"kind": "reject_once", "optionId": "SECRET_OPTION"}],
                },
            }
        )
        await agent.incoming(
            {
                "id": 2,
                "method": "elicitation/create",
                "params": {
                    "sessionId": session,
                    "mode": "form",
                    "message": "SECRET_QUESTION",
                    "requestedSchema": {
                        "properties": {"SECRET_FIELD": {"type": "string"}}
                    },
                },
            }
        )
        self.assertEqual(
            sent[0]["result"]["outcome"],
            {"outcome": "selected", "optionId": "SECRET_OPTION"},
        )
        self.assertEqual(sent[1]["result"], {"action": "cancel"})
        log = output.getvalue()
        self.assertNotIn("SECRET", log)
        self.assertEqual(
            [json.loads(line)["event"] for line in log.splitlines()],
            [
                "session_update",
                "session_update",
                "permission_request",
                "elicitation_request",
            ],
        )

    def test_manual_approval_requires_a_supported_proof(self):
        self.assertEqual(
            probe.approval_changes(
                [{"id": "permission_mode", "currentValue": "manual"}]
            ),
            [],
        )
        self.assertEqual(
            probe.approval_changes(
                [
                    {
                        "id": "permission_mode",
                        "currentValue": "other",
                        "options": [{"value": "manual"}],
                    }
                ]
            ),
            [("permission_mode", "manual")],
        )
        with self.assertRaises(RuntimeError):
            probe.approval_changes([])
        with self.assertRaises(RuntimeError):
            probe.approval_changes(
                [{"id": "permission_mode", "currentValue": "other", "options": []}]
            )

    def test_node_exception_rejects_home_and_sensitive_roots(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            home = Path(temp) / "home"
            narrow = home / ".local/share/mise/installs/node/26"
            for path in (narrow, home / ".ssh", home / "Documents"):
                path.mkdir(parents=True)
            self.assertEqual(verified_node_root(narrow, home=home), narrow.resolve())
            for broad in (
                home,
                home.parent,
                home / ".local",
                home / ".ssh",
                home / "Documents",
            ):
                with self.assertRaises(RuntimeError):
                    verified_node_root(broad, home=home)
            node = narrow / "bin/node"
            node.parent.mkdir()
            node.write_text("#!/bin/sh\n", encoding="utf-8")
            node.chmod(0o700)
            self.assertEqual(node_root_for(node), narrow.resolve())

    def test_probe_output_is_new_and_private(self):
        with tempfile.TemporaryDirectory(dir="/tmp") as temp:
            path = Path(temp) / "probe.jsonl"
            with open_private_log(path) as output:
                output.write("{}\n")
            self.assertEqual(path.stat().st_mode & 0o077, 0)
            with self.assertRaises(FileExistsError):
                open_private_log(path)
            self.assertEqual(path.read_text(encoding="utf-8"), "{}\n")

    def test_model_gate_rejects_other_models_without_recording_credentials_or_prompts(
        self,
    ):
        records = []
        sent = []

        class Response:
            status = 200
            headers = {"Content-Type": "application/json"}

            def __enter__(self):
                return self

            def __exit__(self, *_args):
                return None

            def read1(self, _size):
                if hasattr(self, "done"):
                    return b""
                self.done = True
                return b'{"ok":true}'

            def read(self, size):
                return self.read1(size)

        def fake_upstream(request, timeout):
            sent.append((request, timeout))
            return Response()

        with mock.patch.object(gate_module, "urlopen", side_effect=fake_upstream):
            with gate_module.ModelGate(
                "gpt-6-luna", "SECRET_KEY", lambda **r: records.append(r)
            ) as gate:

                def request(model):
                    body = json.dumps(
                        {
                            "model": model,
                            "input": "SECRET_PROMPT",
                            "max_output_tokens": 9999,
                        }
                    ).encode()
                    return Request(
                        gate.base_url + "/responses",
                        data=body,
                        method="POST",
                        headers={
                            "Authorization": "Bearer SECRET_KEY",
                            "Content-Type": "application/json",
                        },
                    )

                with self.assertRaises(HTTPError) as error:
                    urlopen(request("another-model"), timeout=3)
                self.assertEqual(error.exception.code, 400)
                self.assertEqual(sent, [])
                with urlopen(request("gpt-6-luna"), timeout=3) as response:
                    self.assertEqual(response.read(), b'{"ok":true}')
                upstream, _ = sent[0]
                self.assertEqual(
                    upstream.full_url, "https://api.openai.com/v1/responses"
                )
                self.assertEqual(json.loads(upstream.data)["max_output_tokens"], 1024)
                self.assertNotIn("SECRET", json.dumps(records))

    def test_gate_enforces_stricter_request_and_output_limits_before_forwarding(self):
        records, forwarded, observed = [], [], []

        class Response:
            status = 200
            headers = {"Content-Type": "application/json"}

            def __enter__(self):
                return self

            def __exit__(self, *_args):
                return None

            def read1(self, _size):
                if hasattr(self, "done"):
                    return b""
                self.done = True
                return b"{}"

            def read(self, size):
                return self.read1(size)

        def fake_upstream(request, timeout):
            forwarded.append(json.loads(request.data))
            return Response()

        def observe(body, ordinal):
            observed.append((ordinal, b"fixture-marker" in body))

        with mock.patch.object(gate_module, "urlopen", side_effect=fake_upstream):
            with gate_module.ModelGate(
                "gpt-6-luna",
                "SECRET_KEY",
                lambda **r: records.append(r),
                max_requests=1,
                max_output=16,
                observe_request=observe,
            ) as gate:
                body = json.dumps(
                    {
                        "model": "gpt-6-luna",
                        "input": "fixture-marker SECRET_PROMPT",
                        "max_output_tokens": 100,
                    }
                ).encode()

                def request():
                    return Request(
                        gate.base_url + "/responses",
                        data=body,
                        method="POST",
                        headers={
                            "Authorization": "Bearer SECRET_KEY",
                            "Content-Type": "application/json",
                        },
                    )

                with urlopen(request(), timeout=3) as response:
                    self.assertEqual(response.status, 200)
                with self.assertRaises(HTTPError) as error:
                    urlopen(request(), timeout=3)
                self.assertEqual(error.exception.code, 429)
        self.assertEqual(len(forwarded), 1)
        self.assertEqual(forwarded[0]["max_output_tokens"], 16)
        self.assertEqual(observed, [(1, True)])
        self.assertNotIn("SECRET", json.dumps(records))

    def test_gate_rejects_invalid_or_less_restrictive_limits(self):
        for kwargs in (
            {"max_requests": 0},
            {"max_requests": 9},
            {"max_requests": True},
            {"max_output": 0},
            {"max_output": 1025},
            {"max_output": True},
            {"isolate_client_key": "yes"},
        ):
            with self.assertRaises(ValueError):
                gate_module.ModelGate(
                    "gpt-6-luna", "synthetic", lambda **_r: None, **kwargs
                )

    def test_isolated_client_credential_is_distinct_and_only_real_key_reaches_upstream(
        self,
    ):
        records, sent = [], []

        class Response:
            status = 200
            headers = {"Content-Type": "application/json"}

            def __enter__(self):
                return self

            def __exit__(self, *_args):
                return None

            def read1(self, _size):
                if hasattr(self, "done"):
                    return b""
                self.done = True
                return b"{}"

            def read(self, size):
                return self.read1(size)

        def fake_upstream(request, timeout):
            sent.append(request)
            return Response()

        with mock.patch.object(gate_module, "urlopen", side_effect=fake_upstream):
            with gate_module.ModelGate(
                "gpt-6-luna",
                "UPSTREAM_SECRET",
                lambda **r: records.append(r),
                max_requests=1,
                isolate_client_key=True,
            ) as gate:
                self.assertNotEqual(gate.client_key, "UPSTREAM_SECRET")
                body = json.dumps(
                    {"model": "gpt-6-luna", "input": "synthetic"}
                ).encode()

                def request(key):
                    return Request(
                        gate.base_url + "/responses",
                        data=body,
                        method="POST",
                        headers={
                            "Authorization": f"Bearer {key}",
                            "Content-Type": "application/json",
                        },
                    )

                with self.assertRaises(HTTPError) as error:
                    urlopen(request("UPSTREAM_SECRET"), timeout=3)
                self.assertEqual(error.exception.code, 403)
                with urlopen(request(gate.client_key), timeout=3) as response:
                    self.assertEqual(response.status, 200)
                self.assertEqual(
                    sent[0].get_header("Authorization"), "Bearer UPSTREAM_SECRET"
                )
                self.assertNotIn("UPSTREAM_SECRET", json.dumps(records))
                self.assertNotIn(gate.client_key, json.dumps(records))


if __name__ == "__main__":
    unittest.main()
