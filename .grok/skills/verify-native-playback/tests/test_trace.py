#!/usr/bin/env python3
import copy
import importlib.util
import json
from pathlib import Path
import sys
import tempfile
import unittest

sys.dont_write_bytecode = True
SKILL = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SKILL / "helpers"))
spec = importlib.util.spec_from_file_location("native_verify", SKILL / "scripts/verify.py")
v = importlib.util.module_from_spec(spec)
spec.loader.exec_module(v)


def synthetic(name):
    return {"schema_version": 1, "id": name, "kind": "synthetic",
            "steps": [{"op": "turn", "b": "msgs", "sst": "T", "out": "ok",
                       "mode": "Selected", "raw": "F", "d2": "F", "searched": "T"}],
            "observations": {"protected": [], "results": [], "blobs": [],
                             "states": [], "actions": [], "wire": []}, "unknown": []}


class TraceVerification(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.longMessage = False

    def tearDown(self):
        self.temp.cleanup()

    def write(self, name, value):
        path = self.root / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(value))
        return path

    def verdict(self, trace, **kwargs):
        mode = "constInactive" if trace.get("kind") == "captured" else "perRow"
        return v.trace_verdict(trace, mode=mode, cut="demote", **kwargs)["verdict"]

    def kill_and_restore(self, trace, change):
        original = copy.deepcopy(trace)
        baseline = self.verdict(trace)
        self.assertEqual(baseline, v.VERIFIED)
        broken = copy.deepcopy(trace)
        change(broken)
        self.assertEqual(self.verdict(broken), v.NOT_VERIFIED)
        self.assertEqual(self.verdict(original), baseline)

    def test_missing_abandonment(self):
        trace = synthetic("synthetic-Cancel")
        trace["observations"]["states"] = [
            {"action": "Cancel", "grp": "abandoned", "term": "cancelled", "waiting": []}]
        self.kill_and_restore(trace, lambda t: t["observations"]["states"][0].update(grp="live"))

    def test_early_marker_clear(self):
        trace = synthetic("synthetic-MidSwitch-Send-write-failure")
        trace["observations"]["actions"] = [
            {"action": "MidSwitch", "target": "target-1", "pending": True},
            {"action": "Send", "target": "target-1", "outcome": "wf", "pending": True}]
        self.kill_and_restore(trace, lambda t: t["observations"]["actions"][1].update(pending=False))

    def test_wrong_switch_target(self):
        trace = synthetic("synthetic-MidSwitch-MidSwitch-Send")
        trace["observations"]["actions"] = [
            {"action": "MidSwitch", "target": "target-1", "pending": True},
            {"action": "MidSwitch", "target": "target-2", "pending": True},
            {"action": "Send", "target": "target-2", "outcome": "ok", "pending": False}]
        self.kill_and_restore(trace, lambda t: t["observations"]["actions"][2].update(target="target-1"))

    def test_dropped_signature(self):
        trace = synthetic("synthetic-Send-signed-thinking")
        trace["steps"].append({"op": "turn", "b": "msgs", "sst": "T", "out": "ok", "mode": "Selected",
                               "raw": "T", "d2": "F", "searched": "F"})
        trace["observations"]["protected"] = [
            {"field": "signature", "expected": "signed-byte-hash", "actual": "signed-byte-hash",
             "context": "same-model", "source": "synthetic", "request": "synthetic"}]
        self.kill_and_restore(trace, lambda t: t["observations"]["protected"][0].update(actual=None))

    def test_duplicate_result_on_copied_capture(self):
        trace = json.loads((SKILL / "tests/fixtures/u1-inactive.json").read_text())
        self.kill_and_restore(trace, lambda t: t["observations"]["results"][-1]["ids"].append(
            t["observations"]["results"][-1]["ids"][0]))

    def test_missing_blob_on_copied_capture(self):
        trace = json.loads((SKILL / "tests/fixtures/u1-inactive.json").read_text())
        self.kill_and_restore(trace, lambda t: t["observations"]["blobs"][0].update(present=False))

    def adapter_case(self, replay="d2", second=True, admitted=True, complete=True):
        from trace_adapter import adapt_case
        case = self.root / "redteam/synthetic"
        call = {"type": "server_tool_use", "id": "server-id", "name": "tool_search_tool_regex", "input": {"pattern": "probe"}}
        answer = {"type": "tool_search_tool_result", "tool_use_id": "server-id", "content": []}
        tool = {"type": "tool_search_tool_regex_20251119", "name": "search"}
        self.write("redteam/synthetic/session/chat_history.jsonl", {"type": "user", "content": []})
        if admitted is not None:
            (case / "effective-config.toml").write_text('[model."claude-opus-5.5"]\nsupports_search_tool = ' + str(admitted).lower() + "\n")
        self.write("redteam/synthetic/wire/req-001.json", {"method": "POST", "path": "/v1/messages",
                   "body": {"model": "claude-opus-5.5", "tools": [tool], "messages": []}})
        events = [{"type": "content_block_start", "index": 0, "content_block": call},
                  {"type": "content_block_stop", "index": 0},
                  {"type": "content_block_start", "index": 1, "content_block": answer},
                  {"type": "content_block_stop", "index": 1}]
        if complete:
            events.append({"type": "message_stop"})
        (case / "wire/resp-001.jsonl").write_text(json.dumps({"status": 200}) + "\n" + "\n".join(
            json.dumps({"frame": "data: " + json.dumps(event) + "\n\n"}) for event in events))
        if second:
            blocks = [call, answer] if replay == "raw" else [call] if replay == "orphan" else [
                {**call, "type": "tool_use"}, {"type": "tool_result", "tool_use_id": "server-id", "content": []}]
            self.write("redteam/synthetic/wire/req-002.json", {"method": "POST", "path": "/v1/messages",
                       "body": {"model": "claude-opus-5.5", "tools": [tool], "messages": [{"role": "assistant", "content": blocks}]}})
            (case / "wire/resp-002.jsonl").write_text(json.dumps({"status": 200}) + "\n" + json.dumps(
                {"frame": 'data: {"type":"message_stop"}\n\n'}))
        return adapt_case(case, self.root, [])

    def test_response_search_does_not_imply_selected_replay(self):
        trace = self.adapter_case()
        self.assertEqual([step["mode"] for step in trace["steps"]], ["UNKNOWN", "Inactive"])
        self.assertEqual(trace["steps"][0]["searched"], "T")

    def test_no_next_request_leaves_mode_unknown(self):
        self.assertEqual(self.adapter_case(second=False)["steps"][0]["mode"], "UNKNOWN")

    def test_selected_requires_a_paired_raw_request_not_an_orphan(self):
        self.assertEqual(self.adapter_case(replay="raw")["steps"][1]["mode"], "Selected")
        self.assertEqual(self.adapter_case(replay="orphan")["steps"][1]["mode"], "UNKNOWN")

    def test_admission_without_an_effective_row_is_unknown(self):
        self.assertEqual(self.adapter_case(admitted=None)["steps"][0]["sst"], "UNKNOWN")

    def test_incomplete_response_does_not_become_an_ok_model_turn(self):
        step = self.adapter_case(complete=False)["steps"][0]
        self.assertEqual((step["out"], step["searched"]), ("UNKNOWN", "UNKNOWN"))

    def test_instruction_text_and_null_content_are_not_trace_items(self):
        from trace_adapter import replay
        body = {"messages": [{"role": "assistant", "content": None},
                             {"role": "user", "content": [{"type": "text", "text": "server_tool_use tool_result Selected"}]}]}
        self.assertEqual(replay(body, "msgs", set(), set()), {"mode": "UNKNOWN", "raw": "F", "d2": "F"})

    def test_unrelated_server_tools_are_not_native_search(self):
        from trace_adapter import replay
        body = {"messages": [{"role": "assistant", "content": [
            {"type": "server_tool_use", "name": "web_search", "id": "web-id"},
            {"type": "web_search_tool_result", "tool_use_id": "web-id", "content": []}]}]}
        self.assertEqual(replay(body, "msgs", set(), set()), {"mode": "UNKNOWN", "raw": "F", "d2": "F"})

    def test_offline_cli_baseline_and_failure_use_zero_posts(self):
        import subprocess
        trace = json.loads((SKILL / "tests/fixtures/u1-inactive.json").read_text())
        for broken in (False, True):
            value = copy.deepcopy(trace)
            if broken:
                value["observations"]["blobs"][0]["present"] = False
            path = self.write("trace.json", value)
            process = subprocess.run([sys.executable, "-B", str(SKILL / "scripts/verify.py"), "--checks", "C4-trace",
                                      "--trace-file", str(path)], capture_output=True, text=True, timeout=15)
            receipt = json.loads(process.stdout)
            self.assertEqual(receipt["verdict"], v.NOT_VERIFIED if broken else v.VERIFIED)
            self.assertEqual(process.returncode, 1 if broken else 0)
            self.assertEqual(receipt["forwarded_POSTs"], 0)
            self.assertFalse(process.stderr)

    def test_malformed_trace_or_observations_are_inconclusive(self):
        for trace in (None, {"id": "empty", "steps": None}, {"id": "bad", "steps": [], "observations": None}):
            self.assertEqual(v.trace_verdict(trace)["verdict"], v.INCONCLUSIVE)

    def test_cancelled_tool_result_is_not_a_model_complete_action(self):
        from trace_adapter import session_observation
        self.adapter_case()
        self.write("redteam/synthetic/session/chat_history.jsonl", {"type": "tool_result", "tool_call_id": "cancel-id",
                   "content": "synthetic cancellation", "synthetic_reason": "cancelled"})
        self.write("redteam/synthetic/session/events.jsonl", {"type": "tool_completed", "tool_call_id": "cancel-id", "outcome": "cancelled"})
        _, actions = session_observation(self.root / "redteam/synthetic", self.root)
        self.assertEqual(actions, [])

    def test_original_seven_formal_mutants_are_rejected(self):
        mutants = json.loads((SKILL / "tests/fixtures/formal-mutants.json").read_text())
        self.assertEqual(len(mutants), 7)
        for trace in mutants:
            with self.subTest(trace=trace["id"]):
                self.assertEqual(v.trace_verdict(trace, mode=trace["mode"], cut=trace["cut"])["verdict"], v.NOT_VERIFIED)

    def test_unsafe_model_policy_is_not_a_safety_pass(self):
        trace = json.loads((SKILL / "tests/fixtures/formal-mutants.json").read_text())[3]
        outcome = v.trace_verdict(trace, mode="perRow", cut="leave")
        self.assertEqual(outcome["checker"]["receipt"]["verdict"], "PASS")
        self.assertEqual(outcome["verdict"], v.NOT_VERIFIED)

    def test_printed_fail_with_exit_zero_is_not_verified(self):
        checker = self.root / "checker.py"
        checker.write_text("print('FAIL synthetic trace')\n")
        self.assertEqual(self.verdict(synthetic("printed-fail"), checker=checker), v.NOT_VERIFIED)

    def test_incomplete_or_mismatched_checker_receipt_is_inconclusive(self):
        checker = self.root / "checker.py"
        for receipt in ({"verdict": "PASS"}, {"verdict": "PASS", "complete": True, "id": "other"}):
            checker.write_text("print(" + repr(json.dumps(receipt)) + ")\n")
            self.assertEqual(self.verdict(synthetic("incomplete"), checker=checker), v.INCONCLUSIVE)
            broken = synthetic("incomplete-with-known-violation")
            broken["observations"]["states"] = [{"action": "Cancel", "grp": "live", "term": "cancelled", "waiting": []}]
            self.assertEqual(self.verdict(broken, checker=checker), v.INCONCLUSIVE)

    def test_checker_timeout_is_inconclusive(self):
        checker = self.root / "checker.py"
        checker.write_text("import time\ntime.sleep(10)\n")
        self.assertEqual(self.verdict(synthetic("timeout"), checker=checker, timeout=0.05), v.INCONCLUSIVE)


if __name__ == "__main__":
    unittest.main()
