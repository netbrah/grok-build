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


def sse(node):
    return "event: response.output_item.done\ndata: " + json.dumps(node)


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


class StructuralSseTests(unittest.TestCase):
    def test_t1_reasoning_ciphertext(self):
        node = {"type": "response.output_item.done",
                "item": {"type": "reasoning",
                         "encrypted_content": CIPHERTEXT}}
        self.assertEqual(payload(wiretap.scrub_frame(sse(node), ())), node)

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
        node = {"type": "reasoning", "encrypted_content": SECRET}
        self.assertEqual(payload(wiretap.scrub_frame(sse(node), (SECRET,))),
                         {"type": "reasoning", "encrypted_content": mask(SECRET)})

    def test_t6_anthropic_ciphertext(self):
        for kind, field in PROVIDER_FIELDS[2:]:
            with self.subTest(kind=kind):
                node = {"type": kind, field: CIPHERTEXT}
                self.assertEqual(payload(wiretap.scrub_frame(sse(node), ())), node)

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
            with self.subTest(kind=kind):
                node = {"type": kind, field: "prefix:" + SECRET + ":suffix"}
                cleaned = wiretap.scrub_frame(sse(node), (SECRET,))
                self.assertNotIn(SECRET, cleaned)
                self.assertEqual(payload(cleaned),
                                 {"type": kind,
                                  field: "prefix:" + json.dumps(mask(SECRET), sort_keys=True)
                                  + ":suffix"})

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

    def test_t13_auth_error_fast_path(self):
        with self.subTest(case="known-secret"):
            node = {"error": {"type": "auth_error", "param": SECRET,
                              "message": "denied", "code": "auth"}}
            expected = {"error": {**node["error"], "param": mask(SECRET)}}
            self.assertEqual(payload(wiretap.scrub_frame(sse(node), (SECRET,))),
                             expected)
        with self.subTest(case="no-hit"):
            node = {"error": {"type": "auth_error", "param": "unknown-value",
                              "message": "denied", "code": "auth"}}
            frame = sse(node)
            self.assertEqual(wiretap.scrub_frame(frame, (SECRET,)), frame)


class RawSseTests(unittest.TestCase):
    def test_t7_handler_capture_preserves_ciphertext(self):
        node = {"type": "response.output_item.done",
                "item": {"type": "reasoning",
                         "encrypted_content": CIPHERTEXT}}
        frame = sse(node)
        stream = (frame + "\n\ndata: [DONE]\n\n").encode()
        captured = threading.Event()

        class Upstream(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def do_POST(self):
                self.rfile.read(int(self.headers.get("Content-Length", 0)))
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(stream)))
                self.end_headers()
                self.wfile.write(stream)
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
                self.assertEqual(response.status, 200)
                self.assertEqual(response.read(), stream)
                self.assertTrue(captured.wait(5), "capture did not finish")
                paths = list(Path(directory).glob("resp-*.jsonl"))
                self.assertEqual(len(paths), 1)
                records = [json.loads(line) for line in paths[0].read_text().split("\n")
                           if line]
                frames = [record["frame"] for record in records if "frame" in record]
                self.assertEqual(len(frames), 2)
                injected = [entry for entry in frames
                            if entry.startswith("event: response.output_item.done\n")]
                self.assertEqual(len(injected), 1)
                self.assertEqual(payload(injected[0]), node)
                self.assertEqual(payload(injected[0])["item"]["encrypted_content"],
                                 CIPHERTEXT)
                self.assertEqual(frames[1], "data: [DONE]")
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
