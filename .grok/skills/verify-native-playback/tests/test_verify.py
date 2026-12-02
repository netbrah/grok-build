#!/usr/bin/env python3
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest
from urllib.request import Request

sys.dont_write_bytecode = True
SKILL = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("native_verify", SKILL / "scripts/verify.py")
v = importlib.util.module_from_spec(spec)
spec.loader.exec_module(v)


class Verification(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)

    def tearDown(self):
        self.temp.cleanup()

    def write(self, name, value):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(value))
        return path

    def case(self, native=False, store=True, second=True):
        call = {"type": "server_tool_use", "id": "server-id", "name": "tool_search_tool_regex", "input": {"pattern": "probe"}}
        answer = {"type": "tool_search_tool_result", "tool_use_id": "server-id", "content": [{"type": "tool_reference", "tool_name": "refprobe__cluster_probe"}]}
        self.write("wire/req-001.json", {"method": "POST", "path": "/v1/messages", "body": {"model": "claude-opus-5.5", "tools": [{"name": "probe"}], "messages": []}})
        events = [{"type": "content_block_start", "index": 0, "content_block": {**call, "input": {}}},
                  {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": '{"pattern":'}},
                  {"type": "content_block_delta", "index": 0, "delta": {"type": "input_json_delta", "partial_json": '"probe"}'}},
                  {"type": "content_block_stop", "index": 0},
                  {"type": "content_block_start", "index": 1, "content_block": answer},
                  {"type": "content_block_stop", "index": 1}, {"type": "message_stop"}]
        path = self.root / "wire/resp-001.jsonl"
        path.write_text(json.dumps({"status": 200}) + "\n" + "\n".join(json.dumps({"frame": "data: " + json.dumps(event) + "\n\n"}) for event in events))
        blocks = [call, answer] if native else [{**call, "type": "tool_use"}, {"type": "tool_result", "tool_use_id": "server-id", "content": answer["content"]}]
        self.write("wire/req-002.json", {"method": "POST", "path": "/v1/messages", "body": {"model": "claude-opus-5.5", "tools": [{"name": "probe"}],
                   "messages": [{"role": "assistant", "content": blocks}, {"role": "user", "content": [{"type": "text", "text": "<user_request>\nuse probe again\n</user_request>" if second else "different prompt"}]}]}})
        (self.root / "wire/resp-002.jsonl").write_text(json.dumps({"status": 200}) + "\n" + json.dumps({"frame": 'data: {"type":"message_stop"}\n\n'}))
        if store:
            self.write("session/native_history/authority.json", {"checkpoint": "fixture"})
            self.write("session/native_history/blobs/source.json", {"ordered_blocks": [call, answer]})
            self.write("native-copy-receipt.json", [{"file": str(path), "source_sha256": v.digest(path), "sha256": v.digest(path), "redacted": False}
                                                    for path in (self.root / "session/native_history").rglob("*.json")])
        return v.native_observation(self.root, "claude-opus-5.5", "use probe again")

    def test_inactive_is_observed_even_with_passive_native_files(self):
        self.assertEqual(self.case()["selection"], "Inactive")

    def test_selected_requires_raw_pair_and_store(self):
        self.assertEqual(self.case(native=True)["selection"], "Selected")

    def test_raw_pair_without_store_is_unknown(self):
        self.assertEqual(self.case(native=True, store=False)["selection"], "Unknown")

    def test_missing_second_user_turn_is_unknown(self):
        self.assertEqual(self.case(native=True, second=False)["selection"], "Unknown")

    def test_overall_does_not_hide_failure_or_missing_coverage(self):
        self.assertEqual(v.overall({"C1": v.result(v.NOT_VERIFIED, "Inactive"), "C10": v.result(v.VERIFIED, "control")}), v.NOT_VERIFIED)
        self.assertEqual(v.overall({"C7": v.result(v.INCONCLUSIVE, "unbuilt")}), v.INCONCLUSIVE)
        self.assertEqual(v.overall({"C10": v.result(v.VERIFIED, "control")}), v.VERIFIED)

    def regression(self, statuses, code=0, roster=None, runner_exit=0):
        expected = [name.upper() for name in v.ROSTER]
        names = roster or sorted(expected)
        self.write("report.json", {"rows": [{"id": name, "status": status} for name, status in zip(names, statuses)]})
        self.write("run-verdict.json", {"exit_code": code, "status": "PASS" if code == 0 else "FAIL", "rows_total": 9, "rows_pass": statuses.count("PASS")})
        for name, status in zip(expected, statuses):
            self.write(name.lower() + "/verdict.json", {"case_id": name, "status": status})
        return v.regression_verdict(self.root, expected, runner_exit)

    def test_exact_nine_passes_and_both_exits_are_required(self):
        self.assertEqual(self.regression(["PASS"] * 9)["verdict"], v.VERIFIED)
        self.assertEqual(self.regression(["PASS"] * 9, runner_exit=1)["verdict"], v.NOT_VERIFIED)
        self.assertEqual(self.regression(["PASS"] * 9, code=1)["verdict"], v.NOT_VERIFIED)

    def test_skip_with_runner_exit_zero_fails(self):
        self.assertEqual(self.regression(["PASS"] * 8 + ["SKIP"])["verdict"], v.NOT_VERIFIED)

    def test_noncanonical_report_order_fails(self):
        execution_order = [name.upper() for name in v.ROSTER]
        self.assertEqual(self.regression(["PASS"] * 9, roster=execution_order)["verdict"], v.NOT_VERIFIED)

    def test_roster_substitution_fails(self):
        names = [name.upper() for name in v.ROSTER]
        names[-1] = "DIFFERENT-CASE"
        self.assertEqual(self.regression(["PASS"] * 9, roster=names)["verdict"], v.NOT_VERIFIED)

    def test_shared_cap_survives_another_run(self):
        budget = v.ForwardedBudget(self.root / "budget.json", "one")
        for _ in range(59):
            budget.update(reserve=True)
        second = v.ForwardedBudget(self.root / "budget.json", "two")
        second.update(reserve=True)
        with self.assertRaises(v.PostBudgetExhausted):
            budget.update(reserve=True)
        self.assertEqual(budget.read()["used"], 60)
        self.assertEqual(budget.path.stat().st_mode & 0o777, 0o600)

    def test_legacy_ledger_above_current_cap_cannot_forward_or_reset(self):
        state = {"schema_version": 1, "limit": 80, "used": 78, "runs": {"prior": 78}}
        path = self.write("budget.json", state)
        budget = v.ForwardedBudget(path, "new")
        with self.assertRaises(v.PostBudgetExhausted):
            budget.update(reserve=True)
        self.assertEqual(budget.read(), state)

    def test_budget_wrap_counts_post_attempts_and_refuses_other_origin(self):
        class Opener:
            def open(self, request, **kwargs):
                return "observed"
        budget = v.ForwardedBudget(self.root / "budget.json", "one")
        opener = budget.wrap(Opener())
        self.assertEqual(opener.open(Request("https://llm-proxy-api.ai.eng.redacted.invalid.com/v1/models")), "observed")
        self.assertEqual(budget.read()["used"], 0)
        opener.open(Request("https://llm-proxy-api.ai.eng.redacted.invalid.com/v1/messages", data=b"{}"))
        self.assertEqual(budget.read()["used"], 1)
        with self.assertRaises(ValueError):
            opener.open(Request("https://example.invalid/v1/messages", data=b"{}"))
        self.assertEqual(budget.read()["used"], 1)

    def test_native_copy_and_redaction_preserve_safe_bytes(self):
        source = self.root / "source"
        native = source / "native_history/blobs/one.json"
        native.parent.mkdir(parents=True)
        raw = b'{"ordered_blocks": [ {"type": "server_tool_use"} ]}\n'
        native.write_bytes(raw)
        target = self.root / "copy"
        receipts = v.copy_native(source, target)
        v.scrub_tree(target)
        self.assertEqual((target / "native_history/blobs/one.json").read_bytes(), raw)
        self.assertEqual(receipts[0]["source_sha256"], receipts[0]["sha256"])
        self.assertEqual((target / "native_history/blobs/one.json").stat().st_mode & 0o777, 0o600)

    def test_toml_keys_match_the_redteam_parser(self):
        from common import toml_text
        value = {"model": {"claude-opus-5.5": {"base_url": "https://llm-proxy-api.ai.eng.redacted.invalid.com/v1", "supports_search_tool": True}}}
        text = toml_text(value)
        self.assertIn('[model."claude-opus-5.5"]', text)
        self.assertIn("base_url = ", text)

    def test_profile_transport_pin_is_private_and_removes_direct_auth(self):
        from profiles import profile_source
        source = {"model": {"qwen": {"base_url": "https://onprem.invalid/v1", "env_key": "PLACEHOLDER", "env_http_headers": {"Authorization": "ONPREM_AUTH"}}}}
        profile = {"seed_mode": "operator", "row_overrides": {"qwen": {"base_url": "https://llm-proxy-api.ai.eng.redacted.invalid.com/v1", "env_key": "CODEX_LLM_PROXY_KEY", "env_http_headers": {}}}}
        prepared = profile_source(profile, source)
        self.assertEqual(prepared["model"]["qwen"], profile["row_overrides"]["qwen"])
        self.assertEqual(source["model"]["qwen"]["base_url"], "https://onprem.invalid/v1")
        self.assertEqual(source["model"]["qwen"]["env_http_headers"], {"Authorization": "ONPREM_AUTH"})

    def test_case_binding_keeps_scalar_fixture_command(self):
        case = {"config_patch": {"mcp_servers/refprobe/command": "old-fixture", "model/claude-opus-5.5/supports_search_tool": True}}
        v.bind_case(case, self.root)
        self.assertEqual(case["cwd"], str(self.root))
        self.assertEqual(case["config_patch"], {"mcp_servers/refprobe/command": str(SKILL / "fixtures/refprobe_mcp.py"), "model/claude-opus-5.5/supports_search_tool": True})
        self.assertTrue((SKILL / "fixtures/refprobe_mcp.py").stat().st_mode & 0o111)


if __name__ == "__main__":
    unittest.main(verbosity=2)
