"""Check the benchmark fixtures without building or timing ANSA."""
import json
import unittest

from harness_hot_paths import framed_answer, tool_steps


class HotPathFixtures(unittest.TestCase):
    def test_same_final_message_across_event_counts(self):
        for count in (32, 512):
            wire, total = framed_answer(count)
            rows = [json.loads(line[6:]) for line in wire.splitlines() if line.startswith("data: ")]
            deltas = [e["delta"] for e in rows if e["type"] == "response.output_text.delta"]
            final = rows[-1]["response"]["output"][0]["content"][0]["text"]
            self.assertEqual((total, len(deltas), final), (count + 7, count, "a" * 512))
            self.assertEqual("".join(deltas), final)
            self.assertEqual([e["sequence_number"] for e in rows], list(range(total)))

    def test_incomplete_empty_search_advances_cursor(self):
        steps = tool_steps("empty_search", "token")
        _, args = next(steps)[0]
        self.assertEqual(args["cursor"], "")
        _, args = steps.send([{"matches": [], "next_cursor": "page2"}])[0]
        self.assertEqual(args["cursor"], "page2")
        with self.assertRaises(StopIteration):
            steps.send([{"matches": [], "next_cursor": None}])
