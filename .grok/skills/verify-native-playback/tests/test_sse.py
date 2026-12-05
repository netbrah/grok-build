#!/usr/bin/env python3
import json
from pathlib import Path
import shutil
import tempfile
import unittest

import test_trace
import test_verify
from test_trace import SKILL, v
from trace_adapter import adapt_run, streamed_response
from evidence import response_events


class CapturedSSE(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.longMessage = False

    def tearDown(self):
        self.temp.cleanup()

    def capture(self, frames, indexed=False):
        path = self.root / "response.jsonl"
        rows = [{"status": 200}]
        rows.extend({"frame": frame, **({"frame_index": n} if indexed else {})}
                    for n, frame in enumerate(frames))
        path.write_text("\n".join(json.dumps(row) for row in rows))
        return path

    def test_chunks_reassemble_multiline_events(self):
        text = ': comment\r\nevent: message\r\ndata: {"type":\r\ndata: "message_stop"}\r\n\r\ndata: [DONE]\r\n\r\n'
        expected = ({"status": 200}, [{"type": "message_stop"}])
        for cut in range(1, len(text)):
            path = self.capture([text[:cut], text[cut:]])
            self.assertEqual(v.read_response(path), expected)
            self.assertEqual(streamed_response(path), expected)

    def test_multiple_events_in_one_chunk(self):
        path = self.capture(['data: {"type":"first"}\n\ndata: {"type":"message_stop"}\n\n'])
        self.assertEqual(v.read_response(path)[1], [{"type": "first"}, {"type": "message_stop"}])

    def test_indexed_capture_restores_removed_delimiters(self):
        path = self.capture(['data: {"type":"first"}', 'data: {"type":"message_stop"}'], indexed=True)
        self.assertEqual(v.read_response(path)[1], [{"type": "first"}, {"type": "message_stop"}])

    def test_sse_preserves_data_spaces_and_cr_line_endings(self):
        path = self.root / "raw.response"
        path.write_text('data:{"text":\rdata:  " hello"}\r\r')
        self.assertEqual(response_events(path), [{"text": " hello"}])

    def test_unterminated_event_is_not_complete(self):
        for ending in ("", "\n"):
            path = self.capture(['data: {"type":"message_stop"}' + ending])
            with self.assertRaisesRegex(ValueError, "incomplete captured SSE event"):
                v.read_response(path)

    def test_masked_capture_is_unknown_only_for_its_session(self):
        shutil.copytree(SKILL / "tests/fixtures/pr36-skipped", self.root, dirs_exist_ok=True)
        builder = test_trace.TraceVerification()
        builder.root = self.root
        builder.adapter_case()
        shutil.copyfile(SKILL / "tests/fixtures/pr36-masked-sse.jsonl",
                        self.root / "redteam/synthetic/wire/resp-001.jsonl")
        roster = json.loads((self.root / "roster.json").read_text())
        roster["cases"].insert(0, {"id": "SYNTHETIC"})
        (self.root / "roster.json").write_text(json.dumps(roster))
        observation = v.native_observation(self.root / "redteam/synthetic", "claude-opus-5.5", "probe")
        self.assertEqual(observation["selection"], "Unknown")
        traces = adapt_run(self.root)["traces"]
        self.assertEqual(traces[0]["verdict"], "UNKNOWN")
        self.assertIn("resp-001.jsonl", traces[0]["reason"])
        self.assertIn("490", traces[0]["reason"])
        self.assertEqual(len(v.trace_check(self.root)["sessions"]), 4)

    def test_masked_capture_does_not_abort_c10(self):
        builder = test_verify.Verification()
        builder.root = self.root
        builder.regression(["PASS"] * 9)
        case = self.root / "ts-native-luna-2turn"
        shutil.copyfile(SKILL / "tests/fixtures/pr36-masked-sse.jsonl", case / "wire/resp-001.jsonl")
        check = v.regression_verdict(self.root, [name.upper() for name in v.ROSTER], 0)
        self.assertEqual(check["verdict"], v.INCONCLUSIVE)
        self.assertEqual(check["native_cases"]["TS-NATIVE-LUNA-2TURN"]["verdict"], v.INCONCLUSIVE)
        self.assertIn("resp-001.jsonl", check["native_cases"]["TS-NATIVE-LUNA-2TURN"]["reason"])
        self.assertEqual(set(check["rows"].values()), {"PASS"})
        self.assertIsNone(check["checks"]["parsed_native_deferral"])
        self.assertIsNone(check["checks"]["parsed_client_search_pairs"])
        failed = v.regression_verdict(self.root, [name.upper() for name in v.ROSTER], 1)
        self.assertEqual(failed["verdict"], v.NOT_VERIFIED)


if __name__ == "__main__":
    unittest.main()
