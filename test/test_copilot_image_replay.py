import importlib.util
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "scripts"))
SPEC = importlib.util.spec_from_file_location(
    "image_probe", ROOT / "scripts/probe_copilot_image_replay.py"
)
if SPEC is None or SPEC.loader is None:
    raise ImportError("Could not load the test module")
image_probe = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(image_probe)


class ImageProbeTests(unittest.TestCase):
    def test_input_observation_does_not_expose_content_or_response_identity(self):
        body = {
            "input": [
                {
                    "type": "message",
                    "content": [
                        {"type": "input_text", "text": image_probe.FIRST_PROMPT},
                        {
                            "type": "input_image",
                            "image_url": "data:image/png;base64," + image_probe.IMAGE,
                        },
                        {"type": "input_text", "text": image_probe.FOLLOWUP_PROMPT},
                    ],
                }
            ],
            "previous_response_id": "SECRET_RESPONSE_ID",
        }
        observation = image_probe.input_observation(body)
        self.assertEqual(
            observation,
            {
                "exact_image_in_input": True,
                "first_prompt_in_input": True,
                "followup_prompt_in_input": True,
                "input_image_blocks": 1,
                "exact_image_url_blocks": 1,
                "previous_response_id_present": True,
            },
        )
        self.assertNotIn(image_probe.IMAGE, repr(observation))
        self.assertNotIn("SECRET_RESPONSE_ID", repr(observation))

    def test_observer_records_only_bounded_structural_facts(self):
        client = image_probe.ImageClient.__new__(image_probe.ImageClient)
        client.target = "synthetic-session"
        client.capture_images = True
        client.image_observations = []
        update = {
            "sessionUpdate": "user_message_chunk",
            "content": {
                "type": "image",
                "mimeType": "image/png",
                "data": image_probe.IMAGE,
            },
        }
        client.observe_update("synthetic-session", update)
        self.assertEqual(
            client.image_observations,
            [
                {
                    "same_session": True,
                    "user_message": True,
                    "mime_matches": True,
                    "bytes_match": True,
                }
            ],
        )
        self.assertNotIn(image_probe.IMAGE, repr(client.image_observations))
        client.observe_update(
            "other",
            {
                "sessionUpdate": "agent_message_chunk",
                "content": {
                    "type": "image",
                    "mimeType": "image/jpeg",
                    "data": "invalid",
                },
            },
        )
        self.assertEqual(
            client.image_observations[-1],
            {
                "same_session": False,
                "user_message": False,
                "mime_matches": False,
                "bytes_match": False,
            },
        )
        client.capture_images = False
        client.observe_update("synthetic-session", update)
        self.assertEqual(len(client.image_observations), 2)


if __name__ == "__main__":
    unittest.main()
