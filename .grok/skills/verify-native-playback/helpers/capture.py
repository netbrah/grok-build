import gzip
import hashlib
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import ssl
import threading
import time
from urllib.parse import unquote, urlsplit
import urllib.error
import urllib.request

from common import Redactor, private_write, safe_base, write_json

MAX_BYTES = 32_000_000
HOP_HEADERS = {"host", "connection", "content-length", "transfer-encoding", "accept-encoding", "proxy-connection"}


def origin_prefix(origin):
    return "/verify-grok-route/" + hashlib.sha256(origin.encode()).hexdigest()[:12]


def request_model(path, body):
    route = urlsplit(path).path
    if "/models/" in route and route.rsplit(":", 1)[-1] in ("generateContent", "streamGenerateContent"):
        return unquote(route.split("/models/", 1)[1].rsplit(":", 1)[0])
    return body.get("model") if isinstance(body, dict) else None


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, message, headers, newurl):
        return None


class Capture:
    def __init__(self, directory, routes, catalogue_origin, ca, max_posts=12, timeout=120):
        self.directory = Path(directory)
        self.directory.mkdir(parents=True, mode=0o700, exist_ok=True)
        if any(self.directory.iterdir()):
            raise ValueError("capture directory is not empty; refusing to overwrite evidence")
        self.routes = routes
        self.catalogue_origin = safe_base(catalogue_origin)
        origins = {self.catalogue_origin, *[route["origin"] for route in routes.values()]}
        self.origin_paths = {origin_prefix(origin): origin for origin in origins}
        self.redactor = Redactor()
        self.max_posts = max_posts
        self.timeout = timeout
        self.counter = 0
        self.posts = 0
        self.active = 0
        self.lock = threading.Lock()
        self.opener = urllib.request.build_opener(
            NoRedirect(), urllib.request.ProxyHandler({}),
            urllib.request.HTTPSHandler(context=ssl.create_default_context(cafile=ca)))
        capture = self

        class Handler(BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.0"

            def log_message(self, *_args):
                pass

            def do_GET(self):
                self.forward()

            def do_POST(self):
                self.forward()

            def forward(self):
                with capture.lock:
                    capture.counter += 1
                    sequence = capture.counter
                    capture.active += 1
                    if self.command == "POST":
                        capture.posts += 1
                    admitted = capture.posts <= capture.max_posts
                prefix = capture.directory / f"req-{sequence:04}"
                received = bytearray()
                status = 0
                error = None
                complete = False
                started = time.monotonic()
                try:
                    self.connection.settimeout(capture.timeout)
                    length = int(self.headers.get("Content-Length", "0"))
                    if self.headers.get("Transfer-Encoding") or not 0 <= length <= MAX_BYTES:
                        raise ValueError("invalid request length")
                    raw = self.rfile.read(length)
                    if len(raw) != length:
                        raise ValueError("incomplete request body")
                    decoded = gzip.decompress(raw) if self.headers.get("Content-Encoding") == "gzip" else raw
                    if len(decoded) > MAX_BYTES:
                        raise ValueError("decoded request exceeds capture limit")
                    body = json.loads(decoded) if decoded else None
                    upstream_path = self.path
                    origin = capture.catalogue_origin
                    for local_prefix, target in capture.origin_paths.items():
                        if upstream_path.startswith(local_prefix + "/"):
                            upstream_path = upstream_path[len(local_prefix):]
                            origin = target
                            break
                    if upstream_path.startswith("/verify-grok-route/"):
                        raise ValueError("unknown local origin route")
                    model = request_model(upstream_path, body)
                    path = urlsplit(upstream_path)
                    if any(name.lower() in ("key", "api_key", "access_token") for name, _ in urllib.parse.parse_qsl(path.query)):
                        raise ValueError("credential query parameters are not captured")
                    headers = {name: value for name, value in self.headers.items() if name.lower() not in HOP_HEADERS}
                    request_id = self.headers.get("x-grok-req-id", "")
                    doc = {"sequence": sequence, "method": self.command, "path": upstream_path,
                           "local_path": self.path, "target_origin": origin, "model": model, "header_names": sorted(self.headers.keys()),
                           "request_id": request_id, "body": body,
                           "wire_body_sha256": hashlib.sha256(raw).hexdigest(),
                           "wire_body_bytes": len(raw), "content_encoding": self.headers.get("Content-Encoding")}
                    serialized = json.dumps(doc, ensure_ascii=False).encode()
                    scrubbed = capture.redactor.scrub(serialized)
                    doc["redacted"] = scrubbed != serialized
                    private_write(prefix.with_suffix(".json"), capture.redactor.scrub(json.dumps(doc, ensure_ascii=False)))
                    if not admitted:
                        raise ValueError("forwarded POST budget exhausted")
                    if self.command == "POST":
                        suffixes = {"responses": "/responses", "messages": "/messages", "chat_completions": "/chat/completions"}
                        matches = [route for key, route in capture.routes.items()
                                   if route.get("model", key) == model and route["origin"] == origin
                                   and ((route["backend"] == "generate_content" and "/models/" in path.path)
                                        or path.path.endswith(suffixes.get(route["backend"], "/unsupported-wire")))]
                        if len(matches) != 1:
                            raise ValueError("model/backend has no unique registered capture route")
                        route = matches[0]
                        values = [os.environ[name] for name in route.get("credential_variables", []) if os.environ.get(name)]
                        auth = [value for name, value in headers.items() if name.lower() in ("authorization", "x-api-key", "x-goog-api-key")]
                        if not auth or not all(any(value.split("key=", 1)[-1] in header for value in values) for header in auth):
                            raise ValueError("request credential does not belong to the model route")
                        origin = route["origin"]
                    else:
                        variables = {name for route in capture.routes.values() if route["origin"] == origin
                                     for name in route.get("credential_variables", [])}
                        values = [os.environ[name] for name in variables if os.environ.get(name)]
                        auth = [value for name, value in headers.items() if name.lower() in ("authorization", "x-api-key", "x-goog-api-key")]
                        if auth and not all(any(value.split("key=", 1)[-1] in header for value in values) for header in auth):
                            raise ValueError("metadata credential does not belong to the catalogue origin")
                    request = urllib.request.Request(origin + upstream_path, data=raw if self.command == "POST" else None,
                                                     headers=headers, method=self.command)
                    try:
                        response = capture.opener.open(request, timeout=capture.timeout)
                    except urllib.error.HTTPError as failure:
                        response = failure
                    with response:
                        status = response.status
                        self.send_response(status)
                        self.send_header("Content-Type", response.headers.get("Content-Type", "application/json"))
                        self.send_header("Connection", "close")
                        self.end_headers()
                        while True:
                            chunk = response.read1(65536)
                            if not chunk:
                                complete = True
                                break
                            if len(received) + len(chunk) > MAX_BYTES:
                                raise ValueError("response exceeds capture limit")
                            received.extend(chunk)
                            self.wfile.write(chunk)
                            self.wfile.flush()
                except Exception as failure:
                    error = type(failure).__name__
                    if not status:
                        try:
                            self.send_error(502, "verification capture refused or upstream unavailable")
                        except OSError:
                            pass
                finally:
                    scrubbed = capture.redactor.scrub(bytes(received))
                    private_write(prefix.with_suffix(".response"), scrubbed)
                    write_json(prefix.with_suffix(".receipt.json"), {
                        "status": status, "complete": complete, "error_category": error,
                        "response_sha256": hashlib.sha256(received).hexdigest(),
                        "response_bytes": len(received), "redacted": scrubbed != received,
                        "seconds": round(time.monotonic() - started, 3)})
                    self.close_connection = True
                    with capture.lock:
                        capture.active -= 1

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.port = self.server.server_address[1]
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_args):
        deadline = time.monotonic() + self.timeout + 1
        while self.active and time.monotonic() < deadline:
            time.sleep(0.05)
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=2)
