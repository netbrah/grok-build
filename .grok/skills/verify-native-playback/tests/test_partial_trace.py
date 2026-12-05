#!/usr/bin/env python3
import copy
import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

import test_trace
from test_trace import SKILL, v
from common import sweep
from trace_adapter import adapt_run


class PartialTraceVerification(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(dir=SKILL / "tests")
        self.root = Path(self.temp.name)
        shutil.copytree(SKILL / "tests/fixtures/pr36-skipped", self.root, dirs_exist_ok=True)
        self.assertEqual(sweep([self.root], [])['hit_files'], [])
        self.longMessage = False

    def tearDown(self):
        self.temp.cleanup()

    def add_session(self, broken=False):
        builder = test_trace.TraceVerification()
        builder.root = self.root
        builder.adapter_case()
        if broken:
            path = self.root / "redteam/synthetic/wire/req-002.json"
            request = json.loads(path.read_text())
            blocks = request["body"]["messages"][0]["content"]
            blocks.append(copy.deepcopy(blocks[-1]))
            path.write_text(json.dumps(request))
        roster = json.loads((self.root / "roster.json").read_text())
        roster["cases"].insert(0, {"id": "SYNTHETIC"})
        (self.root / "roster.json").write_text(json.dumps(roster))

    def cli(self, script, *arguments):
        process = subprocess.run([sys.executable, "-B", str(SKILL / script), *arguments],
                                 capture_output=True, text=True, timeout=30)
        self.assertFalse(process.stderr)
        return process, json.loads(process.stdout)

    def test_pr36_skipped_sessions_are_unknown(self):
        bundle = adapt_run(self.root)
        self.assertEqual(len(bundle["traces"]), 3)
        for trace in bundle["traces"]:
            self.assertEqual(trace["verdict"], "UNKNOWN")
            self.assertEqual(trace["reason"], "case SKIP, no session evidence")
        process, receipt = self.cli("scripts/verify.py", "--checks", "C4-trace", "--evidence-run", str(self.root))
        self.assertEqual(receipt["verdict"], v.INCONCLUSIVE)
        self.assertEqual(process.returncode, 1)
        self.assertEqual(len(receipt["checks"]["C4-trace"]["sessions"]), 3)
        self.assertEqual(receipt["forwarded_POSTs"], 0)

    def test_missing_case_directory_is_unknown(self):
        shutil.rmtree(self.root / "redteam")
        checks = v.trace_check(self.root)
        self.assertEqual(checks["verdict"], v.INCONCLUSIVE)
        for check in checks["sessions"].values():
            self.assertEqual(check["verdict"], "UNKNOWN")
            self.assertEqual(check["reason"], "no session evidence")

    def test_existing_session_is_checked_beside_unknown(self):
        self.add_session()
        check = v.trace_check(self.root)
        self.assertIn("checker", check["sessions"]["synthetic"])
        self.assertEqual(check["verdict"], v.INCONCLUSIVE)
        self.assertEqual(check["sessions"]["k5s6-native-sol-2turn"]["verdict"], "UNKNOWN")

    def test_checked_failure_wins_over_unknown(self):
        self.add_session(broken=True)
        process, receipt = self.cli("scripts/verify.py", "--checks", "C4-trace", "--evidence-run", str(self.root))
        check = receipt["checks"]["C4-trace"]
        self.assertEqual(check["sessions"]["synthetic"]["verdict"], v.NOT_VERIFIED)
        self.assertEqual(receipt["verdict"], v.NOT_VERIFIED)
        self.assertEqual(process.returncode, 1)
        self.assertEqual(receipt["forwarded_POSTs"], 0)

    def test_break_proof_without_mutation_evidence_does_not_abort(self):
        case = self.root / "redteam/k5s6-native-opus-2turn-v2/session"
        case.mkdir(parents=True)
        shutil.copyfile(SKILL / "tests/fixtures/pr36-failed-history.jsonl", case / "chat_history.jsonl")
        self.assertEqual(sweep([self.root], [])["hit_files"], [])
        roster = json.loads((self.root / "roster.json").read_text())
        roster["cases"].append({"id": "K5S6-NATIVE-OPUS-2TURN-V2"})
        (self.root / "roster.json").write_text(json.dumps(roster))
        process, receipt = self.cli("tests/prove_trace_breaks.py", str(self.root))
        self.assertEqual(process.returncode, 1)
        breaks = receipt["runs"][0]["breaks"]
        self.assertEqual(len(breaks), 6)
        self.assertEqual([row["baseline"] for row in breaks[-2:]], ["UNKNOWN", "UNKNOWN"])
        self.assertEqual([row["reason"] for row in breaks[-2:]],
                         ["no captured tool result IDs", "no captured native blob references"])

    def test_break_proof_without_captured_session_does_not_abort(self):
        process, receipt = self.cli("tests/prove_trace_breaks.py", str(self.root))
        self.assertEqual(process.returncode, 1)
        self.assertEqual(receipt["forwarded_POSTs"], 0)
        run = receipt["runs"][0]
        self.assertEqual(run["C4_baseline"], v.INCONCLUSIVE)
        self.assertEqual(len(run["breaks"]), 6)
        self.assertEqual([row["baseline"] for row in run["breaks"][-2:]], ["UNKNOWN", "UNKNOWN"])
        self.assertTrue(all(row["reason"] for row in run["breaks"][-2:]))
        self.assertTrue(all(row["broken"] == v.NOT_VERIFIED for row in run["breaks"][:4]))


if __name__ == "__main__":
    unittest.main()
