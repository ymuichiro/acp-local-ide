import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent.parent / "scripts"))
from probe_copilot_resource_replay import FILE_NAME, ResourceClient


class ResourceObservationTests(unittest.TestCase):
    def client(self):
        client = ResourceClient.__new__(ResourceClient)
        client.target = "expected"
        client.uri = "file:///synthetic/secret.txt"
        client.capturing = True
        client.links = []
        client.embedded = 0
        client.user_text_has_filename = False
        return client

    def test_only_expected_user_session_is_observed(self):
        client = self.client()
        link = {
            "sessionUpdate": "user_message_chunk",
            "content": {"type": "resource_link", "uri": client.uri, "name": FILE_NAME},
        }
        client.observe_update("other", link)
        client.observe_update(
            "expected", {**link, "sessionUpdate": "agent_message_chunk"}
        )
        self.assertEqual(client.links, [])
        client.observe_update("expected", link)
        self.assertEqual(client.links, [{"uri_matches": True, "name_matches": True}])
        self.assertNotIn(client.uri, repr(client.links))
        client.observe_update(
            "expected",
            {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": FILE_NAME},
            },
        )
        self.assertTrue(client.user_text_has_filename)

    def test_unmatched_link_and_observation_bound(self):
        client = self.client()
        link = {
            "sessionUpdate": "user_message_chunk",
            "content": {
                "type": "resource_link",
                "uri": "file:///different",
                "name": "other",
            },
        }
        for _ in range(32):
            client.observe_update("expected", link)
        self.assertFalse(client.links[0]["uri_matches"])
        self.assertFalse(client.links[0]["name_matches"])
        with self.assertRaises(RuntimeError):
            client.observe_update("expected", link)


if __name__ == "__main__":
    unittest.main()
