import hashlib
import http.client
import json
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
import tempfile
import threading
import unittest

import wiretap


SECRET = "sk_test_" + "q" * 24
CIPHERTEXT = "cipherPrefixSk_" + "a" * 24 + "="
PROVIDER_FIELDS = (("reasoning", "encrypted_content"),
                   ("compaction", "encrypted_content"),
                   ("thinking", "signature"),
                   ("signature_delta", "signature"),
                   ("redacted_thinking", "data"))


def sse(node, event="response.output_item.done"):
    return "event: " + event + "\ndata: " + json.dumps(node)


def payload(frame):
    parts = []
    for line in frame.split("\n"):
        if line.startswith("data:"):
            value = line[5:].removesuffix("\r")
            parts.append(value[1:] if value.startswith(" ") else value)
    return json.loads("\n".join(parts))


def mask(value):
    return {"masked": True,
            "sha256_12": hashlib.sha256(value.encode()).hexdigest()[:12],
            "len": len(value)}


def provider_payloads(node):
    return (("item", {"item": node}),
            ("response.output", {"response": {"output": [node]}}),
            ("output", {"output": [node]}),
            ("content_block", {"content_block": node}),
            ("delta", {"delta": node}),
            ("message.content", {"message": {"content": [node]}}),
            ("content", {"content": [node]}))


class StructuralSseTests(unittest.TestCase):
    def test_t1_reasoning_ciphertext(self):
        for kind, field in PROVIDER_FIELDS[:2]:
            for path, node in provider_payloads({"type": kind, field: CIPHERTEXT}):
                with self.subTest(kind=kind, path=path):
                    self.assertEqual(wiretap.scrub_frame(sse(node), ()), sse(node))

    def test_t2_exact_secret_in_delta(self):
        frame = sse({"delta": "before " + SECRET + " after"})
        cleaned = wiretap.scrub_frame(frame, (SECRET,))
        self.assertEqual(cleaned.split("\n")[0], frame.split("\n")[0])
        self.assertEqual(payload(cleaned),
                         {"delta": mask("before " + SECRET + " after")})
        self.assertNotIn(SECRET, cleaned)

    def test_t3_shape_in_error_message(self):
        cleaned = wiretap.scrub_frame(sse({"error": {"message": SECRET}}), ())
        self.assertEqual(payload(cleaned), {"error": {"message": mask(SECRET)}})

    def test_t4_untouched_frame(self):
        frame = ': note\nevent: ping\ndata: { "delta": "hello é" }\n'
        self.assertEqual(wiretap.scrub_frame(frame, ()), frame)

    def test_t5_exact_secret_in_ciphertext(self):
        for kind, field in PROVIDER_FIELDS:
            nodes = provider_payloads({"type": kind, field: SECRET})
            expected = provider_payloads({"type": kind, field: mask(SECRET)})
            for (path, node), (_, result) in zip(nodes, expected):
                with self.subTest(kind=kind, path=path):
                    self.assertEqual(payload(wiretap.scrub_frame(sse(node), (SECRET,))),
                                     result)

    def test_t6_anthropic_ciphertext(self):
        for kind, field in PROVIDER_FIELDS[2:]:
            for path, node in provider_payloads({"type": kind, field: CIPHERTEXT}):
                with self.subTest(kind=kind, path=path):
                    self.assertEqual(wiretap.scrub_frame(sse(node), ()), sse(node))

    def test_t8_nonprovider_key_collisions(self):
        nodes = ({"type": "tool_use", "input": {"signature": SECRET}},
                 {"encrypted_content": SECRET})
        expected = ({"type": "tool_use", "input": {"signature": mask(SECRET)}},
                    {"encrypted_content": mask(SECRET)})
        for node, result in zip(nodes, expected):
            with self.subTest(node=node):
                self.assertEqual(payload(wiretap.scrub_frame(sse(node), ())), result)

    def test_t9_embedded_exact_in_provider_fields(self):
        for kind, field in PROVIDER_FIELDS:
            nodes = provider_payloads({"type": kind, field: "prefix:" + SECRET + ":suffix"})
            replacement = "prefix:" + json.dumps(mask(SECRET), sort_keys=True) + ":suffix"
            expected = provider_payloads({"type": kind, field: replacement})
            for (path, node), (_, result) in zip(nodes, expected):
                with self.subTest(kind=kind, path=path):
                    cleaned = wiretap.scrub_frame(sse(node), (SECRET,))
                    self.assertNotIn(SECRET, cleaned)
                    self.assertEqual(payload(cleaned), result)

    def test_t10_crlf_changed_payload(self):
        prefix = 'event: delta\r\n: comment\r\nid: 17\r\n'
        frame = prefix + 'data:' + json.dumps({"delta": SECRET, "text": "é"}) + '\r\n'
        cleaned = wiretap.scrub_frame(frame, (SECRET,))
        self.assertTrue(cleaned.startswith(prefix))
        self.assertTrue(cleaned.endswith('\r\n'))
        self.assertEqual(payload(cleaned), {"delta": mask(SECRET), "text": "é"})
        self.assertIn('"text":"é"', cleaned)

    def test_t11_multiline_data(self):
        frame = 'event: delta\ndata: {\n: between\ndata: "delta": "' + SECRET + '"}\n'
        cleaned = wiretap.scrub_frame(frame, ())
        self.assertEqual(payload(cleaned), {"delta": mask(SECRET)})
        self.assertEqual(sum(line.startswith("data:")
                             for line in cleaned.split("\n")), 1)
        self.assertEqual(cleaned.split("\n")[0], 'event: delta')
        self.assertIn('\n: between\n', cleaned)

    def test_t12_done_and_unicode_separator(self):
        for frame in ('event: done\ndata: [DONE]\n',
                      'data: { "delta": "before\u2028after" }\r\n',
                      'data: {\r\ndata: "delta": "hello"}\r\n'):
            with self.subTest(frame=frame):
                self.assertEqual(wiretap.scrub_frame(frame, ()), frame)

    def test_t13_auth_error_always_masks_param(self):
        for value in (SECRET, "unknown-value"):
            with self.subTest(value=value):
                node = {"error": {"type": "auth_error", "param": value,
                                  "message": "denied", "code": "auth"}}
                expected = {"error": {**node["error"], "param": mask(value)}}
                self.assertEqual(payload(wiretap.scrub_frame(sse(node), (SECRET,))),
                                 expected)
                self.assertEqual(json.loads(wiretap.scrub_frame(json.dumps(node), (SECRET,))),
                                 expected)

    def test_auth_error_masks_nested_param(self):
        node = {"type": "auth_error", "param": {"token": "opaque-value"}}
        result = payload(wiretap.scrub_frame(sse(node), ()))
        self.assertNotIn("opaque-value", json.dumps(result))
        self.assertTrue(result["param"]["masked"])

    def test_decoded_json_error_fields(self):
        token = "A" * 40
        text = r'{"error":{"message":"' + token + r'","param":"\u0068idden-key"}}'
        expected = {"error": {"message": mask(token), "param": mask("hidden-key")}}
        cleaned = wiretap.scrub_frame(text, ("hidden-key",))
        self.assertEqual(json.loads(cleaned), expected)
        frame = "event: error\ndata: " + text.replace(",", ",\ndata: ")
        self.assertEqual(payload(wiretap.scrub_frame(frame, ("hidden-key",))), expected)

    def test_t15_touched_unicode_separator(self):
        text = "before\u2028after"
        node = {"delta": SECRET, "text": text}
        frame = "event: delta\ndata: " + json.dumps(node, ensure_ascii=False)
        cleaned = wiretap.scrub_frame(frame, ())
        self.assertEqual(payload(cleaned), {"delta": mask(SECRET), "text": text})
        self.assertIn(text, cleaned)


class RawSseTests(unittest.TestCase):
    def test_split_crlf_auth_error_is_scrubbed_in_capture_only(self):
        node = {"error": {"type": "auth_error", "param": "opaque-value"}}
        expected = {"error": {"type": "auth_error", "param": mask("opaque-value")}}
        for status in (200, 401):
            with self.subTest(status=status):
                self.assert_capture(node, expected, event="error", newline="\r\n", status=status)

    def test_t7_handler_capture_preserves_ciphertext(self):
        node = {"type": "response.output_item.done",
                "item": {"type": "reasoning",
                         "encrypted_content": CIPHERTEXT}}
        result = self.assert_capture(node, node)
        self.assertEqual(result["item"]["encrypted_content"], CIPHERTEXT)

    def test_t14_tool_input_type_spoofing(self):
        inputs = ({"type": "thinking", "signature": SECRET},
                  [{"type": "reasoning", "encrypted_content": SECRET}])
        expected_inputs = ({"type": "thinking", "signature": mask(SECRET)},
                           [{"type": "reasoning", "encrypted_content": mask(SECRET)}])
        for value, expected_input in zip(inputs, expected_inputs):
            node = {"type": "content_block_start", "content_block": {
                "type": "tool_use", "name": "echo", "input": value}}
            expected = {**node, "content_block": {
                **node["content_block"], "input": expected_input}}
            with self.subTest(input_type=type(value).__name__, mode="direct"):
                cleaned = wiretap.scrub_frame(sse(node, event="content_block_start"), ())
                self.assertEqual(payload(cleaned), expected)
                self.assertNotIn(SECRET, cleaned)
            with self.subTest(input_type=type(value).__name__, mode="pipeline"):
                self.assert_capture(node, expected, event="content_block_start")

    def assert_capture(self, node, expected, event="response.output_item.done",
                       newline="\n", status=200):
        frame = sse(node, event=event)
        stream = (frame + "\n\ndata: [DONE]\n\n").replace("\n", newline).encode()
        captured = threading.Event()

        class Upstream(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers.get("Content-Length", 0)))
                self.send_response(status)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(stream)))
                self.end_headers()
                split = stream.index(b"data:") + 7
                self.wfile.write(stream[:split])
                self.wfile.write(stream[split:])
                self.wfile.flush()

        class Tap(wiretap.Handler):
            route_map = None
            credential_env = {}
            ambient_key = ""

            def _forward(self, method):
                try:
                    super()._forward(method)
                finally:
                    captured.set()

        with tempfile.TemporaryDirectory() as directory:
            Tap.capture = wiretap.Capture(directory, "")
            upstream = HTTPServer(("127.0.0.1", 0), Upstream)
            Tap.upstream = "http://127.0.0.1:%d" % upstream.server_port
            tap = HTTPServer(("127.0.0.1", 0), Tap)
            threads = [threading.Thread(target=server.serve_forever)
                       for server in (upstream, tap)]
            for thread in threads:
                thread.start()
            connection = http.client.HTTPConnection("127.0.0.1", tap.server_port,
                                                    timeout=5)
            try:
                connection.request("POST", "/v1/responses", body='{"model":"test"}',
                                   headers={"Content-Type": "application/json"})
                response = connection.getresponse()
                self.assertEqual(response.status, status)
                self.assertEqual(response.read(), stream)
                self.assertTrue(captured.wait(5), "capture did not finish")
                paths = list(Path(directory).glob("resp-*.jsonl"))
                self.assertEqual(len(paths), 1)
                records = [json.loads(line) for line in paths[0].read_text().split("\n")
                           if line]
                frames = [record["frame"] for record in records if "frame" in record]
                self.assertEqual(len(frames), 2)
                injected = [entry for entry in frames
                            if entry.startswith("event: " + event + newline)]
                self.assertEqual(len(injected), 1)
                self.assertEqual(payload(injected[0]), expected)
                self.assertEqual(frames[1], "data: [DONE]")
                return payload(injected[0])
            finally:
                connection.close()
                for server in (tap, upstream):
                    server.shutdown()
                    server.server_close()
                for thread in threads:
                    thread.join(timeout=5)
                    self.assertFalse(thread.is_alive())


if __name__ == "__main__":
    unittest.main()
