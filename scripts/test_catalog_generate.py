#!/usr/bin/env python3
"""Credential selection at the catalog generator's HTTP boundary."""

import contextlib
import http.server
import importlib.util
import io
import json
import os
from pathlib import Path
import tempfile
import threading
import unittest
from unittest.mock import patch


spec = importlib.util.spec_from_file_location(
    "catalog_generate", Path(__file__).with_name("catalog_generate.py")
)
generator = importlib.util.module_from_spec(spec)
spec.loader.exec_module(generator)


class CatalogCredentialTests(unittest.TestCase):
    def run_capture(self, extra_args, expected_key):
        requests = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                requests.append((self.path, self.headers.get("Authorization")))
                if self.path == "/model_group/info":
                    data = {"data": [{"model_group": "test-model", "max_input_tokens": 8192}]}
                elif self.path == "/v1/models":
                    data = {"data": [{"id": "test-model"}]}
                else:
                    data = {"data": []}
                body = json.dumps(data).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_args):
                pass

        with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler) as server:
            thread = threading.Thread(target=server.serve_forever, daemon=True)
            thread.start()
            try:
                with tempfile.TemporaryDirectory() as temp:
                    output = Path(temp) / "catalog.json"
                    args = [
                        "catalog_generate.py", "--base",
                        f"http://127.0.0.1:{server.server_port}", "--out", str(output),
                        *extra_args,
                    ]
                    env = {
                        "APEX_LLM_PROXY_KEY": "apex-generator-key",
                        "CODEX_LLM_PROXY_KEY": "unrelated-codex-key",
                        "NO_PROXY": "127.0.0.1", "no_proxy": "127.0.0.1",
                    }
                    with patch.dict(os.environ, env, clear=True), patch("sys.argv", args):
                        with contextlib.redirect_stderr(io.StringIO()):
                            generator.main()
                    self.assertEqual(json.loads(output.read_text())["model_count"], 1)
            finally:
                server.shutdown()
                thread.join()
        self.assertEqual(len(requests), 3)
        self.assertTrue(all(key == f"Bearer {expected_key}" for _, key in requests), requests)

    def test_default_uses_apex_key_with_conflicting_codex_key(self):
        self.run_capture([], "apex-generator-key")

    def test_explicit_key_env_override_is_preserved(self):
        self.run_capture(["--key-env", "CODEX_LLM_PROXY_KEY"], "unrelated-codex-key")


if __name__ == "__main__":
    unittest.main()
