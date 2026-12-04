import json
import sys
import unittest
from pathlib import Path
from urllib.error import HTTPError
from urllib.request import Request, urlopen

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
from probe_copilot_multi_session import spawn_sandbox
from probe_copilot_tool_provider import MODEL, SyntheticProvider
from probe_engine_session_info import synthetic_request_count_ok


class SyntheticLaunchSafetyTests(unittest.IsolatedAsyncioTestCase):
    async def test_restart_probe_rejects_unbounded_launch_settings_before_spawning(
        self,
    ):
        for settings in ({"model": "other"}, {"context": "--yolo"}):
            with self.assertRaises(ValueError):
                await spawn_sandbox("unused", None, None, None, "unused", **settings)


class SyntheticToolProviderTests(unittest.TestCase):
    def test_two_text_turns_are_explicitly_bounded(self):
        for args in (
            {"text_turns": 2},
            {"text_only": True, "text_turns": 0},
            {"text_only": True, "text_turns": 3},
            {"text_only": True, "text_turns": True},
        ):
            with self.assertRaises(ValueError):
                SyntheticProvider(lambda **_: None, **args)
        with SyntheticProvider(
            lambda **_: None, text_only=True, text_turns=2
        ) as provider:
            request = Request(
                provider.base_url + "/responses",
                data=json.dumps({"model": MODEL, "stream": True}).encode(),
                headers={"Authorization": f"Bearer {provider.key}"},
            )
            for _ in range(2):
                with urlopen(request, timeout=3) as response:
                    self.assertIn("SYNTHETIC_DONE", response.read().decode())
            with self.assertRaises(HTTPError) as error:
                urlopen(request, timeout=3)
            self.assertEqual(error.exception.code, 400)

    def test_text_only_provider_never_sends_a_tool_call_and_accepts_one_request(self):
        for args in (
            {"tool_call": True},
            {"second_session": True},
            {"crash_tool": True},
        ):
            with self.assertRaises(ValueError):
                SyntheticProvider(lambda **_: None, text_only=True, **args)
        recorded = []
        with SyntheticProvider(
            lambda **row: recorded.append(row), text_only=True
        ) as provider:
            value = {
                "model": MODEL,
                "stream": True,
                "input": "SECRET_SYNTHETIC_PROMPT",
                "tools": [
                    {
                        "type": "function",
                        "name": "bash",
                        "parameters": {"properties": {"command": {"type": "string"}}},
                    }
                ],
            }
            request = Request(
                provider.base_url + "/responses",
                data=json.dumps(value).encode(),
                headers={"Authorization": f"Bearer {provider.key}"},
            )
            with urlopen(request, timeout=3) as response:
                stream = response.read().decode()
                self.assertIn("SYNTHETIC_DONE", stream)
                self.assertNotIn("function_call", stream)
            with self.assertRaises(HTTPError) as limit:
                urlopen(request, timeout=3)
            self.assertEqual(limit.exception.code, 400)
            self.assertEqual(provider.requests, 2)
            self.assertNotIn("SECRET_SYNTHETIC_PROMPT", str(recorded))
            self.assertNotIn(provider.key, str(recorded))

    def test_engine_probe_counts_synthetic_requests_by_scenario(self):
        self.assertTrue(synthetic_request_count_ok("synthetic_tool", 1))
        self.assertFalse(synthetic_request_count_ok("synthetic_tool", 2))
        self.assertTrue(synthetic_request_count_ok("synthetic_tool_allow", 3))
        self.assertTrue(synthetic_request_count_ok("synthetic_tool_allow", 4))
        self.assertFalse(synthetic_request_count_ok("synthetic_tool_allow", 2))
        self.assertTrue(synthetic_request_count_ok("synthetic_tool_reused", 2))
        self.assertFalse(synthetic_request_count_ok("synthetic_tool_reused", 3))
        self.assertTrue(synthetic_request_count_ok("synthetic_tool_replay", 2))
        self.assertFalse(synthetic_request_count_ok("synthetic_tool_replay", 3))
        self.assertTrue(synthetic_request_count_ok("synthetic_image_replay", 1))
        self.assertFalse(synthetic_request_count_ok("synthetic_image_replay", 0))
        self.assertFalse(synthetic_request_count_ok("synthetic_image_replay", 2))
        self.assertFalse(synthetic_request_count_ok("other", 1))

    def test_optional_observer_only_receives_admitted_synthetic_requests(self):
        observations, recorded = [], []

        def observe(value, ordinal):
            observations.append((ordinal, "MARKER" in json.dumps(value.get("input"))))

        with SyntheticProvider(
            lambda **row: recorded.append(row), text_only=True, observe_request=observe
        ) as provider:
            request = Request(
                provider.base_url + "/responses",
                data=json.dumps(
                    {"model": MODEL, "stream": True, "input": "MARKER"}
                ).encode(),
                headers={"Authorization": f"Bearer {provider.key}"},
            )
            with urlopen(request, timeout=3) as response:
                response.read()
            with self.assertRaises(HTTPError):
                urlopen(request, timeout=3)
            self.assertEqual(observations, [(1, True)])
            self.assertNotIn("MARKER", str(recorded))

    def test_fixed_tool_response_is_local_bounded_and_does_not_record_prompt_or_key(
        self,
    ):
        recorded = []
        with SyntheticProvider(
            lambda **row: recorded.append(row), tool_call=True
        ) as provider:

            def request(path, *, key=None, body=None):
                return Request(
                    provider.base_url + path,
                    data=body,
                    headers={
                        "Authorization": f"Bearer {key or provider.key}",
                        "Content-Type": "application/json",
                    },
                )

            with self.assertRaises(HTTPError) as invalid:
                urlopen(request("/models", key="wrong"), timeout=3)
            self.assertEqual(invalid.exception.code, 403)
            with urlopen(request("/models"), timeout=3) as response:
                self.assertEqual(json.load(response)["data"][0]["id"], MODEL)

            value = {
                "model": MODEL,
                "stream": True,
                "input": "SECRET_SYNTHETIC_PROMPT",
                "tools": [
                    {
                        "type": "function",
                        "name": "bash",
                        "parameters": {"properties": {"command": {"type": "string"}}},
                    }
                ],
            }
            payload = json.dumps(value).encode()
            with urlopen(request("/responses", body=payload), timeout=3) as response:
                stream = response.read().decode()
                self.assertEqual(
                    response.headers.get_content_type(), "text/event-stream"
                )
                self.assertIn("response.function_call_arguments.done", stream)
                self.assertIn("acp_interaction_marker.txt", stream)
            with urlopen(request("/responses", body=payload), timeout=3) as response:
                self.assertIn("SYNTHETIC_DONE", response.read().decode())
            with self.assertRaises(HTTPError) as limit:
                urlopen(request("/responses", body=payload), timeout=3)
            self.assertEqual(limit.exception.code, 400)
            self.assertEqual(provider.requests, 3)
            self.assertNotIn("SECRET_SYNTHETIC_PROMPT", str(recorded))
            self.assertNotIn(provider.key, str(recorded))

    def test_wrong_model_and_missing_tool_cannot_request_a_tool_call(self):
        with SyntheticProvider(lambda **_: None, tool_call=True) as provider:

            def post(value):
                request = Request(
                    provider.base_url + "/responses",
                    data=json.dumps(value).encode(),
                    headers={"Authorization": f"Bearer {provider.key}"},
                )
                with self.assertRaises(HTTPError) as error:
                    urlopen(request, timeout=3)
                self.assertEqual(error.exception.code, 400)

            post({"model": "unexpected", "stream": True, "tools": []})
            post({"model": MODEL, "stream": True, "tools": []})

    def test_identifier_shaped_agent_text_is_not_written_to_structural_log(self):
        recorded = []
        with SyntheticProvider(
            lambda **row: recorded.append(row), text_only=True
        ) as provider:
            value = {
                "model": MODEL,
                "stream": True,
                "tools": [
                    {
                        "name": "SECRET_TOOL",
                        "parameters": {"properties": {"SECRET_FIELD": {}}},
                    }
                ],
            }
            request = Request(
                provider.base_url + "/responses",
                data=json.dumps(value).encode(),
                headers={"Authorization": f"Bearer {provider.key}"},
            )
            with urlopen(request, timeout=3) as response:
                response.read()
        self.assertNotIn("SECRET", json.dumps(recorded))
        self.assertEqual(recorded[0]["tool_count"], 1)

    def test_explicit_two_session_mode_has_two_fixed_calls_and_a_limit(self):
        with SyntheticProvider(
            lambda **_: None, tool_call=True, second_session=True
        ) as provider:
            value = {
                "model": MODEL,
                "stream": True,
                "tools": [
                    {
                        "type": "function",
                        "name": "bash",
                        "parameters": {"properties": {"command": {"type": "string"}}},
                    }
                ],
            }
            for index in range(4):
                request = Request(
                    provider.base_url + "/responses",
                    data=json.dumps(value).encode(),
                    headers={"Authorization": f"Bearer {provider.key}"},
                )
                with urlopen(request, timeout=3) as response:
                    result = response.read().decode()
                    self.assertEqual(
                        "acp_interaction_marker.txt" in result, index in (0, 2)
                    )
            with self.assertRaises(HTTPError) as limit:
                urlopen(request, timeout=3)
            self.assertEqual(limit.exception.code, 400)

    def test_crash_probe_tool_is_fixed_and_cannot_enable_multiple_sessions(self):
        with self.assertRaises(ValueError):
            SyntheticProvider(lambda **_: None, crash_tool=True)
        with self.assertRaises(ValueError):
            SyntheticProvider(
                lambda **_: None, tool_call=True, crash_tool=True, second_session=True
            )
        with SyntheticProvider(
            lambda **_: None, tool_call=True, crash_tool=True
        ) as provider:
            value = {
                "model": MODEL,
                "stream": True,
                "tools": [
                    {
                        "type": "function",
                        "name": "bash",
                        "parameters": {"properties": {"command": {"type": "string"}}},
                    }
                ],
            }
            request = Request(
                provider.base_url + "/responses",
                data=json.dumps(value).encode(),
                headers={"Authorization": f"Bearer {provider.key}"},
            )
            with urlopen(request, timeout=3) as response:
                result = response.read().decode()
                self.assertIn("acp_crash_started.txt", result)
                self.assertIn("acp_crash_done.txt", result)
                self.assertNotIn("acp_interaction_marker.txt", result)


if __name__ == "__main__":
    unittest.main()
