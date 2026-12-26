"""Offline wiretap CLI tests. Both ends bind to ephemeral loopback ports."""
import http.client
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import threading
import unittest


HOST = "127.0.0.1"
CANARY = "loopback-only-canary"
FIRST = b'data: {"delta":"first"}\n\n'
LAST = b'data: [DONE]\n\n'


class Origin(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *args):
        pass

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        self.server.requests.append((self.command, self.path, body))
        if self.path == "/redirect":
            self.send_response(302)
            self.send_header("Location", "/elsewhere")
            data = b"first hop"
        elif self.path == "/stream":
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.send_header("Content-Length", str(len(FIRST + LAST)))
            self.end_headers()
            self.wfile.write(FIRST)
            self.server.finish_stream.wait(10)
            self.wfile.write(LAST)
            return
        else:
            self.send_response(200)
            data = b"ok"
        if "Authorization" in self.headers:
            self.send_header("X-Api-Key", self.headers["Authorization"])
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    do_GET = do_POST


class WiretapTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.capture = Path(tmp.name) / "capture"
        self.origin = ThreadingHTTPServer((HOST, 0), Origin)
        self.origin.requests = []
        self.origin.finish_stream = threading.Event()
        thread = threading.Thread(target=self.origin.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(self.origin.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(self.origin.shutdown)
        self.addCleanup(self.origin.finish_stream.set)

    def start(self, *flags, script="wiretap.py", **env):
        proc = subprocess.Popen(
            [sys.executable, "-B", str(Path(__file__).with_name(script)),
             "--port", "0", "--upstream", f"http://{HOST}:{self.origin.server_port}",
             "--capture", str(self.capture), *flags],
            env={"no_proxy": "*", "WIRETAP_AMBIENT_KEY": CANARY, **env},
            stdout=subprocess.PIPE, text=True)
        self.addCleanup(proc.stdout.close)
        self.addCleanup(proc.wait, timeout=5)
        self.addCleanup(proc.terminate)
        line = proc.stdout.readline()
        match = re.search(r"listening on 127\.0\.0\.1:(\d+)", line)
        self.assertIsNotNone(match, line)
        self.port = int(match.group(1))
        return self.client()

    def client(self):
        conn = http.client.HTTPConnection(HOST, self.port, timeout=5)
        self.addCleanup(conn.close)
        return conn

    def request(self, conn, path, status, *, method="POST", body=b"{}", headers=None):
        conn.request(method, path, body=body, headers=headers or {})
        response = conn.getresponse()
        self.assertEqual(response.status, status)
        data = response.read()
        return response, data

    def test_post_budget_is_reserved_before_stream_finishes(self):
        conn = self.start("--max-forwarded-posts", "1")
        conn.request("POST", "/stream", b"{}")
        stream = conn.getresponse()
        self.assertEqual((stream.status, stream.version), (200, 11))
        self.assertTrue(stream.chunked)
        self.assertIsNone(stream.getheader("Content-Length"))
        self.assertEqual(stream.read(len(FIRST)), FIRST)
        self.request(self.client(), "/responses", 429)
        self.origin.finish_stream.set()
        self.assertEqual(stream.read(), LAST)
        self.request(conn, "/responses", 429)
        self.assertEqual(self.origin.requests, [("POST", "/stream", b"{}")])
        self.assertEqual(sorted(p.name for p in self.capture.iterdir()),
                         ["req-001.json", "resp-001.jsonl"])
        frames = (self.capture / "resp-001.jsonl").read_text().splitlines()[1:]
        self.assertEqual([json.loads(line)["frame"].encode() for line in frames],
                         [FIRST.rstrip(), LAST.rstrip()])

    def test_zero_budget_still_allows_get(self):
        conn = self.start("--max-forwarded-posts", "0")
        self.request(conn, "/responses", 429)
        self.request(conn, "/models", 200, method="GET", body=None)
        self.assertEqual(self.origin.requests, [("GET", "/models", b"")])

    def test_disallowed_paths_are_local_and_free(self):
        conn = self.start("--max-forwarded-posts", "2",
                          "--allow-post-path", "/responses",
                          "--allow-post-path", "/messages")
        for path in ("/notresponses", "/responses/extra", "/other?q=/responses"):
            self.request(conn, path, 403)
        self.assertEqual(list(self.capture.iterdir()), [])
        self.request(conn, "/v1/responses?stream=1", 200)
        self.request(conn, "/messages", 200)
        self.request(conn, "/responses", 429)
        self.assertEqual([path for _, path, _ in self.origin.requests],
                         ["/v1/responses?stream=1", "/messages"])

    def test_unrouted_model_does_not_consume_budget(self):
        routes = {"known": {"origin": f"http://{HOST}:{self.origin.server_port}"}}
        conn = self.start("--max-forwarded-posts", "1",
                          WIRETAP_ROUTE_MAP=json.dumps(routes))
        self.request(conn, "/responses", 400, body=b'{"model":"unknown"}')
        body = b'{"model":"known"}'
        self.request(conn, "/responses", 200, body=body)
        self.request(conn, "/responses", 429, body=body)
        self.assertEqual(self.origin.requests, [("POST", "/responses", body)])

    def test_redirect_relayed_without_a_second_hop(self):
        conn = self.start("--max-forwarded-posts", "1")
        response, data = self.request(conn, "/redirect", 302)
        self.assertEqual(response.getheader("Location"), "/elsewhere")
        self.assertEqual(data, b"first hop")
        self.request(conn, "/responses", 429)
        self.assertEqual(self.origin.requests, [("POST", "/redirect", b"{}")])

    def test_authorization_is_forwarded_but_masked_in_both_captures(self):
        conn = self.start()
        auth = "Bearer " + CANARY
        response, _ = self.request(conn, "/responses", 200,
                                   headers={"Authorization": auth, "X-Echo": CANARY})
        self.assertEqual(response.getheader("X-Api-Key"), auth)
        for name, headers in (("req-001.json", ["Authorization", "X-Echo"]),
                              ("resp-001.jsonl", ["X-Api-Key"])):
            text = (self.capture / name).read_text()
            self.assertNotIn(CANARY, text)
            record, _ = json.JSONDecoder().raw_decode(text)
            for header in headers:
                self.assertTrue(record["headers"][header]["masked"])

    def test_holdtap_holds_only_the_marked_child(self):
        parent = self.capture.parent / "parent"
        parent.write_text("root")
        conn = self.start("--max-forwarded-posts", "1", script="holdtap.py",
                          ASMOKE_HOLD_MARKER="hold-me", ASMOKE_HOLD_MAX_S="0.05",
                          ASMOKE_HOLD_PARENT_SID_FILE=str(parent))
        body = b'{"input":"hold-me"}'
        _, data = self.request(conn, "/responses", 200, body=body,
                               headers={"x-grok-session-id": "child"})
        self.assertIn(b": asmo-hold keepalive", data)
        self.assertEqual(list(self.capture.iterdir()), [])
        self.request(conn, "/responses", 200, body=body,
                     headers={"x-grok-session-id": "root"})
        self.assertEqual(self.origin.requests, [("POST", "/responses", body)])


if __name__ == "__main__":
    unittest.main()
