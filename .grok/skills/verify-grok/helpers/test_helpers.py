#!/usr/bin/env python3
import argparse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
from unittest.mock import patch
import urllib.request

from capture import Capture, request_model
from common import child_env, private_write, sanitized_config, sweep, toml_text, write_json
from evidence import check_drive, role
from verify_grok import cleanup, stop_group


class Helpers(unittest.TestCase):
    def test_path_model_and_auxiliary_roles(self):
        self.assertEqual(request_model("/v1beta/models/gemini-3.8-flash:streamGenerateContent?alt=sse", {}), "gemini-3.8-flash")
        self.assertEqual(request_model("/v1/messages", {"model": "claude-opus-5.5"}), "claude-opus-5.5")
        for body in ({"tools": [{"name": "session_title"}]},
                     {"tools": [{"type": "function", "function": {"name": "session_title"}}]},
                     {"tools": [{"functionDeclarations": [{"name": "session_title"}]}]}):
            self.assertEqual(role({"method": "POST", "body": body}), "title")
        self.assertEqual(role({"method": "POST", "body": {}, "request_id": "xai-turn-summary-1"}), "dashboard")
        self.assertEqual(role({"method": "POST", "body": {"instructions": "Write ONE sentence recap body for a user returning from idle"}}), "recap")
        self.assertEqual(role({"method": "POST", "body": {"tools": [{"codeExecution": {}}]}}), "primary")

    def test_shared_wire_model_on_distinct_backends(self):
        config, routes = sanitized_config({"model": {
            "qwen": {"api_backend": "responses", "model": "qwen"},
            "qwen-messages": {"api_backend": "messages", "model": "qwen"},
        }})
        self.assertEqual(set(routes), {"responses:qwen", "messages:qwen"})
        self.assertEqual(set(config["model"]), {"qwen", "qwen-messages"})

    def test_sanitization_bake_and_pinned_toolchain_homes(self):
        source = {"endpoints": {"models_base_url": "https://example.test/v1"},
                  "agent": {"definition": "/operator/private-agent"},
                  "model": {"gemini-3.8-flash": {"api_backend": "generate_content", "server_tools": "code_execution",
                                                "api_key": "not-a-retained-field", "extra_headers": {"Authorization": "not-retained"}}}}
        config, routes = sanitized_config(source)
        self.assertNotIn("agent", config)
        self.assertNotIn("api_key", config["model"]["gemini-3.8-flash"])
        self.assertEqual(config["model"]["gemini-3.8-flash"]["extra_headers"], {})
        self.assertEqual(__import__("tomllib").loads(toml_text(config)), config)
        baked, _routes = sanitized_config(source, [{"id": "gemini-3.8-flash", "api_backend": "generate_content", "server_tools": "code_execution"}])
        self.assertNotIn("models_base_url", baked["endpoints"])
        self.assertNotIn("models_list_url", baked["endpoints"])
        self.assertEqual({key: baked["endpoints"][key] for key in ("xai_api_base_url", "cli_chat_proxy_base_url")},
                         {"xai_api_base_url": "http://127.0.0.1:1/v1", "cli_chat_proxy_base_url": "http://127.0.0.1:1/v1"})
        self.assertEqual(set(baked["model"]["gemini-3.8-flash"]), {"base_url", "env_key"})
        env = child_env({"routes": routes, "temp_root": "/tmp/verify-grok-offline", "evidence": "/tmp/verify-grok-evidence-offline",
                         "cargo_home": "/operator/.cargo", "rustup_home": "/operator/.rustup"})
        self.assertEqual((env["CARGO_HOME"], env["RUSTUP_HOME"]), ("/operator/.cargo", "/operator/.rustup"))
        self.assertEqual(env["HOME"], "/tmp/verify-grok-offline/user-home")

    def test_real_capture_checker_catches_removed_declaration(self):
        with tempfile.TemporaryDirectory(prefix="verify-grok-offline-") as directory:
            drive = Path(directory)
            write_json(drive / "actions.json", [{"label": "turn-1", "kind": "turn", "ok": True, "text": "OK", "expected": ["OK"]}])
            request = {"sequence": 1, "method": "POST", "path": "/v1beta/models/gemini-3.8-flash:streamGenerateContent", "body": {"tools": [{"functionDeclarations": [{"name": "read_file"}]}]}}
            write_json(drive / "wire/req-0001.json", request)
            write_json(drive / "wire/req-0001.receipt.json", {"status": 200, "complete": True})
            private_write(drive / "wire/req-0001.response", 'data: {"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":"OK"}]}}]}\n\n')
            result = check_drive(drive, "gemini-declaration")
            self.assertEqual(result["status"], "FAIL")
            self.assertFalse(result["checks"]["codeExecution_declared"])
            request["body"]["tools"].append({"codeExecution": {}})
            write_json(drive / "wire/req-0001.json", request)
            self.assertEqual(check_drive(drive, "gemini-declaration")["status"], "PASS")

    def test_secret_sweep_uses_literal_patterns_and_requires_key(self):
        with tempfile.TemporaryDirectory(prefix="verify-grok-sweep-") as directory:
            key = "offline" + "credential" * 3
            with patch.dict(os.environ, {"CODEX_LLM_PROXY_KEY": key}):
                private_write(Path(directory) / "bad.txt", key)
                result = sweep([directory])
                self.assertEqual(result["hit_files"], [str(Path(directory) / "bad.txt")])
                self.assertEqual(result["pattern_file_mode"], "0600")
                self.assertTrue(result["pattern_file_removed"])
            with patch.dict(os.environ, {}, clear=True):
                with self.assertRaisesRegex(ValueError, "unset"):
                    sweep([directory])

    def test_capture_preserves_three_wire_bodies_and_caps_posts(self):
        received = []

        class Upstream(BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                received.append(self.rfile.read(int(self.headers["Content-Length"])))
                body = b'{"candidates":[{"finishReason":"STOP","content":{"parts":[{"text":"OK"}]}}]}'
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

        server = ThreadingHTTPServer(("127.0.0.1", 0), Upstream)
        thread = threading.Thread(target=server.serve_forever, daemon=True)
        thread.start()
        origin = f"http://127.0.0.1:{server.server_address[1]}"
        routes = {name: {"origin": origin, "backend": backend, "credential_variables": ["VERIFY_GROK_TEST_CREDENTIAL"]}
                  for name, backend in (("sol", "responses"), ("opus", "messages"), ("gemini", "generate_content"))}
        try:
            with tempfile.TemporaryDirectory(prefix="verify-grok-capture-") as directory, patch.dict(os.environ, {"VERIFY_GROK_TEST_CREDENTIAL": "offline-capture-credential"}):
                bodies = [b'{"model":"sol","input":[],"store":false}', b'{"model":"opus","messages":[]}', b'{"contents":[]}']
                paths = ["/v1/responses", "/v1/messages", "/v1beta/models/gemini:streamGenerateContent?alt=sse"]
                with Capture(directory, routes, origin, None, max_posts=3, timeout=5) as capture:
                    for path, body in zip(paths, bodies):
                        request = urllib.request.Request(f"http://127.0.0.1:{capture.port}" + path, data=body,
                                                         headers={"Authorization": "Bearer offline-capture-credential"})
                        with urllib.request.urlopen(request, timeout=5) as response:
                            self.assertEqual(response.status, 200)
                            response.read()
                    with self.assertRaises(urllib.error.HTTPError) as rejected:
                        urllib.request.urlopen(request, timeout=5)
                    rejected.exception.close()
                self.assertEqual(received, bodies)
                records = [json.loads(path.read_text()) for path in Path(directory).glob("req-*.json") if not path.name.endswith(".receipt.json")]
                self.assertEqual([record["model"] for record in sorted(records, key=lambda record: record["sequence"])][:3], ["sol", "opus", "gemini"])
                self.assertTrue(all("offline-capture-credential" not in path.read_text() for path in Path(directory).glob("req-*.json")))
        finally:
            server.shutdown()
            server.server_close()
            thread.join(timeout=2)

    def test_cleanup_preserves_evidence_and_rejects_foreign_marker(self):
        from common import digest
        with tempfile.TemporaryDirectory(prefix="verify-grok-cleanup-") as directory:
            parent = Path(directory).resolve()
            root = parent / "owned"
            run = parent / "proof"
            root.mkdir()
            source = parent / "source.toml"
            binary = parent / "binary"
            private_write(source, "x = 1\n")
            private_write(binary, "offline-only")
            state = {"owner": "test-owner", "evidence": str(run), "temp_root": str(root), "operator_home": str(Path.home()),
                     "source_config": str(source), "source_config_sha256": digest(source), "binary": str(binary), "binary_sha256": digest(binary), "cleaned": False}
            write_json(run / "state.json", state)
            private_write(run / "seed.toml", "x = 1\n")
            private_write(run / "proof.txt", "retained")
            write_json(root / "owner.json", {"owner": "foreign", "evidence": str(run)})
            with self.assertRaisesRegex(ValueError, "ownership"):
                cleanup(argparse.Namespace(run=run))
            self.assertTrue(root.is_dir())
            write_json(root / "owner.json", {"owner": "test-owner", "evidence": str(run)})
            self.assertEqual(cleanup(argparse.Namespace(run=run)), 0)
            self.assertFalse(root.exists())
            self.assertEqual((run / "proof.txt").read_text(), "retained")

    def test_stop_only_the_owned_process_group(self):
        first = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"], start_new_session=True)
        other = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"], start_new_session=True)
        try:
            stop_group(first)
            self.assertIsNotNone(first.poll())
            self.assertIsNone(other.poll())
        finally:
            stop_group(first)
            stop_group(other)

    def test_bundled_fixture_stdio_protocol(self):
        for name, count in (("refprobe_mcp.py", 1), ("fleet_mcp.py", 300)):
            fixture = Path(__file__).resolve().parents[1] / "fixtures" / name
            messages = [{"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-06-18"}},
                        {"jsonrpc": "2.0", "id": 2, "method": "tools/list"}]
            process = subprocess.run([sys.executable, str(fixture)], input="".join(json.dumps(message) + "\n" for message in messages),
                                     text=True, capture_output=True, env={}, timeout=5)
            self.assertEqual(process.returncode, 0)
            replies = [json.loads(line) for line in process.stdout.splitlines()]
            self.assertEqual(replies[0]["result"]["protocolVersion"], "2025-06-18")
            self.assertEqual(len(replies[1]["result"]["tools"]), count)
            self.assertTrue(all(tool["inputSchema"]["type"] == "object" for tool in replies[1]["result"]["tools"]))

    def test_gemini_failed_execution_and_wrong_integer_cannot_pass(self):
        with tempfile.TemporaryDirectory(prefix="verify-grok-code-check-") as directory:
            drive = Path(directory)
            parts = [{"executableCode": {"language": "PYTHON", "code": "print(5736396)"}, "thoughtSignature": "offline-signature"},
                     {"codeExecutionResult": {"outcome": "OUTCOME_FAILED", "output": "5736396\n", "id": "offline-result"}}]
            bodies = [{"tools": [{"codeExecution": {}}]}, {"tools": [{"codeExecution": {}}], "contents": [{"role": "model", "parts": parts}]},
                      {"model": "claude-opus-5.5", "tools": [{"name": "read_file"}]}]
            paths = ["/v1beta/models/gemini-3.8-flash:streamGenerateContent", "/v1beta/models/gemini-3.8-flash:streamGenerateContent", "/v1/messages"]
            actions = [{"label": f"turn-{i}", "kind": "turn", "start_sequence": i, "end_sequence": i,
                        "text": text, "expected": [text], "ok": True} for i, text in enumerate(("5736396", "5736413", "5736413"), 1)]
            write_json(drive / "actions.json", actions)
            for i, (path, body) in enumerate(zip(paths, bodies), 1):
                write_json(drive / f"wire/req-{i:04}.json", {"sequence": i, "method": "POST", "path": path, "body": body})
                write_json(drive / f"wire/req-{i:04}.receipt.json", {"status": 200, "complete": True})
            first = [{"candidates": [{"finishReason": "STOP", "content": {"parts": parts}}]}]
            private_write(drive / "wire/req-0001.response", json.dumps(first))
            private_write(drive / "wire/req-0002.response", 'data: {"candidates":[{"finishReason":"STOP"}]}\n\n')
            private_write(drive / "wire/req-0003.response", 'data: {"type":"message_stop"}\n\n')
            result = check_drive(drive, "gemini-code")
            self.assertFalse(result["checks"]["native_executions_succeeded"])
            self.assertEqual(result["status"], "FAIL")
            parts[1]["codeExecutionResult"]["outcome"] = "OUTCOME_OK"
            private_write(drive / "wire/req-0001.response", json.dumps(first))
            write_json(drive / "wire/req-0002.json", {"sequence": 2, "method": "POST", "path": paths[1], "body": bodies[1]})
            self.assertEqual(check_drive(drive, "gemini-code")["status"], "PASS")
            actions[1]["text"] = "57364130"
            write_json(drive / "actions.json", actions)
            self.assertFalse(check_drive(drive, "gemini-code")["checks"]["answer_turn-2_5736413"])

    def test_baked_window_default_uses_real_public_meta_field(self):
        from verify_grok import check_windows
        with tempfile.TemporaryDirectory(prefix="verify-grok-window-check-") as directory:
            run = Path(directory)
            windows = [262144, 500000, 1000000]
            expected = {name: {"context_window": 1000000, "context_windows": windows}
                        for name in ["claude-opus-5.5", *[f"row-{i}" for i in range(10)]]}
            write_json(run / "baked-expectations.json", expected)
            write_json(run / "acp-new.json", {"result": {"models": {"availableModels": [
                {"modelId": name, "_meta": {"totalContextTokens": values["context_window"], "contextWindows": windows}}
                for name, values in expected.items()]}}})

            class Session:
                session_id = "offline-session"
                def call(self, method, params, timeout):
                    self.asserted = method == "session/set_model" and params["_meta"]["contextWindow"] in windows
                    return {"result": {}} if self.asserted else {"error": {}}

            result = check_windows({"evidence": str(run)}, run, Session())
            self.assertEqual(result["status"], "PASS")


if __name__ == "__main__":
    unittest.main(verbosity=2)
