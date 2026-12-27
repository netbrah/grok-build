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
        self.server.headers_seen.append(self.headers)
        if self.path == "/redirect":
            self.send_response(self.server.redirect_code)
            self.send_header("Location", self.server.location)
            self.send_header("X-First-Hop", "yes")
            data = b"first hop"
        elif self.path == "/auth-error":
            self.send_response(200)
            self.send_header("Content-Type", "application/json")
            data = b'{"error":{"type":"auth_error",\n\n"param":"opaque-value"}}'
        elif self.path == "/stream" or self.path.endswith(":streamGenerateContent?alt=sse"):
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
    do_PUT = do_POST
    do_DELETE = do_POST


class WiretapTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.capture = Path(tmp.name) / "capture"
        self.origin = self.start_origin()

    def start_origin(self):
        origin = ThreadingHTTPServer((HOST, 0), Origin)
        origin.requests = []
        origin.headers_seen = []
        origin.location = "/elsewhere"
        origin.redirect_code = 302
        origin.finish_stream = threading.Event()
        thread = threading.Thread(target=origin.serve_forever, args=(0.02,))
        thread.start()
        self.addCleanup(origin.server_close)
        self.addCleanup(thread.join)
        self.addCleanup(origin.shutdown)
        self.addCleanup(origin.finish_stream.set)
        return origin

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
        data = response.read()
        self.assertEqual(response.status, status)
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

    def test_empty_map_never_sends_fallback_credentials(self):
        conn = self.start(WIRETAP_ROUTE_MAP="{}", XAI_API_KEY="fallback-key")
        self.request(conn, "/", 200, method="GET", body=None)
        for method in ("GET", "PUT", "DELETE"):
            with self.subTest(method=method):
                self.request(conn, "/v1/models", 400, method=method, body=None)
        self.assertEqual(self.origin.requests, [])

    def test_json_blank_lines_do_not_split_error_fields(self):
        conn = self.start()
        _, data = self.request(conn, "/auth-error", 200)
        self.assertEqual(json.loads(data)["error"]["param"], "opaque-value")
        frames = (self.capture / "resp-001.jsonl").read_text().splitlines()[1:]
        self.assertEqual(len(frames), 1)
        captured = json.loads(json.loads(frames[0])["frame"])
        self.assertTrue(captured["error"]["param"]["masked"])

    def test_mapped_methods_use_only_the_selected_origin(self):
        selected = self.start_origin()
        routes = {"known": {"origin": f"http://{HOST}:{selected.server_port}",
                            "credential_variable": "ROUTE_KEY"}}
        conn = self.start(WIRETAP_ROUTE_MAP=json.dumps(routes),
                          XAI_API_KEY="fallback-key", ROUTE_KEY="selected-key")
        for method in ("GET", "PUT", "DELETE"):
            with self.subTest(method=method):
                self.request(conn, "/v1/models", 200, method=method, body=b'{"model":"known"}')
                self.assertEqual(self.origin.requests, [])
                self.assertEqual(selected.requests[-1][0], method)
                self.assertEqual(selected.headers_seen[-1]["Authorization"], "Bearer selected-key")
                self.request(conn, "/v1/models", 400, method=method, body=None)
        self.assertEqual(len(selected.requests), 3)
        self.assertEqual(self.origin.requests, [])

    def test_mapped_target_requires_origin_form(self):
        routes = {"known": {"origin": f"http://{HOST}:{self.origin.server_port}"}}
        conn = self.start(WIRETAP_ROUTE_MAP=json.dumps(routes), XAI_API_KEY="selected-key")
        self.request(conn, "?alt=sse", 400, body=b'{"model":"known"}')
        self.assertEqual(self.origin.requests, [])

    def test_mapped_key_replaces_all_child_credentials(self):
        headers = {"Authorization": "child-one", "X-Api-Key": "child-two",
                   "X-Goog-Api-Key": "child-three"}
        routes = {name: {"origin": f"http://{HOST}:{self.origin.server_port}",
                         "credential_variable": "ROUTE_KEY",
                         "credential_header": name.lower()} for name in headers}
        conn = self.start(WIRETAP_ROUTE_MAP=json.dumps(routes), ROUTE_KEY="selected-key")
        for index, name in enumerate(headers, 1):
            with self.subTest(name=name):
                self.request(conn, "/responses", 200, headers=headers,
                             body=json.dumps({"model": name}))
                sent = self.origin.headers_seen[-1]
                expected = "Bearer selected-key" if name == "Authorization" else "selected-key"
                self.assertEqual({k: sent.get_all(k) for k in headers if k in sent},
                                 {name: [expected]})
                captured = json.loads((self.capture / f"req-{index:03}.json").read_text())
                for key in headers:
                    self.assertTrue(captured["headers"][key]["masked"])

    def test_authenticated_redirect_returns_first_response_only(self):
        selected = self.start_origin()
        routes = {"known": {"origin": f"http://{HOST}:{selected.server_port}"}}
        conn = self.start(WIRETAP_ROUTE_MAP=json.dumps(routes), XAI_API_KEY="selected-key")
        for code in (301, 302, 303, 307, 308):
            with self.subTest(code=code):
                selected.redirect_code = code
                selected.location = ("custom:target" if code == 308 else
                                     f"http://{HOST}:{self.origin.server_port}/elsewhere")
                response, data = self.request(conn, "/redirect", code, body=b'{"model":"known"}')
                self.assertEqual(selected.headers_seen[-1]["Authorization"], "Bearer selected-key")
                self.assertEqual(self.origin.requests, [])
                self.assertEqual(response.getheader("Location"), selected.location)
                self.assertEqual(response.getheader("X-First-Hop"), "yes")
                self.assertEqual(data, b"first hop")

    def test_gemini_model_in_resource_path(self):
        selected = self.start_origin()
        selected.finish_stream.set()
        routes = {model: {"origin": f"http://{HOST}:{selected.server_port}",
                          "credential_header": "x-goog-api-key"}
                  for model in ("gemini", "other", "publishers/google/models/vertex")}
        conn = self.start(WIRETAP_ROUTE_MAP=json.dumps(routes), XAI_API_KEY="google-key")
        path = "/v1beta/models/gemini:streamGenerateContent?alt=sse"
        body = b'{"contents":[]}'
        self.request(conn, path.replace("gemini", "unknown"), 400, body=body)
        self.assertEqual(json.loads((self.capture / "unrouted.jsonl").read_text())["body_model"],
                         "unknown")
        with self.subTest(case="disagreement"):
            self.request(conn, path, 400, body=b'{"model":"other"}')
            self.assertEqual(selected.requests, [])
        response, data = self.request(conn, path, 200, body=body)
        self.assertEqual(response.getheader("Content-Type"), "text/event-stream")
        self.assertEqual(data, FIRST + LAST)
        self.assertEqual(selected.requests, [("POST", path, body)])
        self.assertEqual(selected.headers_seen[0]["x-goog-api-key"], "google-key")
        self.request(conn, "/v1/publishers/google/models/vertex:generateContent", 200, body=body)
        self.assertEqual(self.origin.requests, [])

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

    def test_hold_and_skip_log_only_paths(self):
        parent = self.capture.parent / "parent"
        parent.write_text("root")
        log = self.capture.parent / "hold.jsonl"
        conn = self.start(script="holdtap.py", ASMOKE_HOLD_LOG=str(log),
                         ASMOKE_HOLD_MARKER="hold-me", ASMOKE_HOLD_MAX_S="0.01",
                         ASMOKE_HOLD_PARENT_SID_FILE=str(parent))
        endpoint = "/v1/responses"
        target = endpoint + "?key=synthetic-secret&stream=true"
        body = b'{"input":"hold-me"}'
        for sid in ("child", "root", ""):
            self.request(conn, target, 200, body=body, headers={"x-grok-session-id": sid})

        self.assertEqual(self.origin.requests, [("POST", target, body)] * 2)
        text = log.read_text()
        records = [json.loads(line) for line in text.splitlines()]
        self.assertEqual([r["event"] for r in records],
                         ["hold_begin", "hold_end", "hold_skip_parent", "hold_skip_unbound"])
        self.assertNotIn("synthetic-secret", text)
        self.assertEqual([r["path"] for r in records if "path" in r], [endpoint] * 3)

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

    def test_accept_encoding_is_forced_to_identity_upstream(self):
        conn = self.start()
        self.request(conn, "/responses", 200,
                     headers={"Accept-Encoding": "gzip, br, deflate"})
        sent = self.origin.headers_seen[-1]
        self.assertEqual(sent.get_all("Accept-Encoding"), ["identity"])
        captured = json.loads((self.capture / "req-001.json").read_text())
        self.assertEqual(captured["headers"]["Accept-Encoding"], "gzip, br, deflate")


if __name__ == "__main__":
    unittest.main()
