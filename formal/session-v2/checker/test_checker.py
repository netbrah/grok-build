import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

from check_trace import check
from matrix import Case, ROOT, read_matrix
from run_tlc import verify


CHECKER = ROOT / "checker"
TRACES = CHECKER / "traces"


def cli(*args, checker=CHECKER):
    return subprocess.run([sys.executable, "-B", checker / "check_trace.py", *args],
                          capture_output=True, text=True)


class TraceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "observation.json"

    def change(self, name, edit):
        data = json.loads((TRACES / f"{name}.json").read_text())
        edit(data["events"])
        self.path.write_text(json.dumps(data))
        return self.path

    def test_all_expected_verdicts(self):
        result = cli("--matrix")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("FAIL", result.stdout)

    def test_standalone_fails_even_between_passing_traces(self):
        good = TRACES / "raw-fallback.json"
        result = cli(good, TRACES / "opaque-leak.json", good)
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("FAIL opaque-leak.json", result.stderr)
        self.assertIn("CrossProviderCompactionReadableFallback", result.stderr)

    def test_malformed_input_never_matches_a_negative(self):
        for data in ("", "FAIL", "{}", '{"model":"JournalAtomicity","events":[]}'):
            with self.subTest(data=data):
                self.path.write_text(data)
                self.assertNotEqual(cli(self.path).returncode, 0)
        path = self.change("opaque-leak", lambda events: events.append({"op": "FAIL"}))
        with self.assertRaises(ValueError):
            check(path)

    def test_old_generation_cannot_extend_the_current_prefix(self):
        path = self.change("late-frame-sealed", lambda e: e[-1]["frames"].append([1, 4, 104]))
        self.assertEqual(check(path), "SealedGenerationBoundaryExcludesLateWrites")

    def test_wrong_crc_rejected_before_read(self):
        def damage(events):
            del events[3:]
            events[-1]["prev_end_crc32c"] += 1
        self.assertEqual(check(self.change("late-frame-sealed", damage)), "DamagedSealRejected")

    def test_switch_cannot_keep_remote_cursor_on_local_summary(self):
        def stale_cursor(events):
            events[-1]["through"] = 40
        self.assertEqual(check(self.change("summary-fallback", stale_cursor)),
                         "CrossProviderCompactionReadableFallback")

    def test_retry_success_is_exactly_200(self):
        for status in (201, 400, 401, 503):
            with self.subTest(status=status):
                path = self.change("failed-retry-overlay", lambda e: e[1].update(http=status))
                self.assertEqual(check(path), "NoOverlayOnFailedRetry")
        path = self.change("failed-retry-overlay", lambda e: e[1].update(http=200))
        self.assertEqual(check(path), "-")

    def test_rejection_scoped_by_target(self):
        path = self.change("retry-target", lambda e: e[-1].update(sent=["a2"]))
        self.assertEqual(check(path), "SurgicalSigSuppressKeepsOtherTurns")

    def test_anthropic_ascii_boundary(self):
        for key in ("x" * 64, "x" * 65, "a.b", "z\n", "é"):
            def rename(events):
                for event in (events[1], events[-1]):
                    event["pairs"][0].update(call=key, result=key)
                if len(key) != 64:
                    del events[2:]
            with self.subTest(key=key):
                path = self.change("profile-roundtrip", rename)
                self.assertEqual(check(path), "-" if len(key) == 64 else "ToolCallIdConformsToTargetRegex")

    def test_pairing_and_id_stability(self):
        for changed in ({"result": "wrong"}, {"call": "new", "result": "new"}):
            path = self.change("profile-roundtrip", lambda e: e[-1]["pairs"][0].update(changed))
            self.assertEqual(check(path), "ToolCallResultBijection")


class MatrixTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "suite"
        shutil.copytree(ROOT, self.root)
        self.checker = self.root / "checker"
        self.matrix = self.checker / "verdicts.tsv"

    def test_corrupt_or_missing_row(self):
        original = self.matrix.read_text().splitlines()
        for rows in ([], original[:-1], original + [original[-1]],
                     [s.replace("VIOLATION", "FAIL", 1) for s in original]):
            self.matrix.write_text("\n".join(rows) + "\n")
            with self.assertRaises(ValueError):
                read_matrix(self.root)

    def test_deleted_config_and_row_still_detected(self):
        cfg = "M_JA_IgnoreProcessScope.cfg"
        (self.root / "cfg" / cfg).unlink()
        lines = self.matrix.read_text().splitlines(keepends=True)
        self.matrix.write_text("".join(line for line in lines if cfg not in line))
        with self.assertRaisesRegex(ValueError, "mutant inventory"):
            read_matrix(self.root)

    def test_unregistered_config(self):
        (self.root / "cfg" / "M_extra.cfg").touch()
        with self.assertRaises(ValueError):
            read_matrix(self.root)

    def test_wrong_expected_violation_and_surviving_trace(self):
        target = self.checker / "traces" / "opaque-leak.json"
        original = self.matrix.read_text()
        self.matrix.write_text(original.replace(
            "opaque-leak.json\tVIOLATION\tCrossProviderCompactionReadableFallback",
            "opaque-leak.json\tVIOLATION\tBaseSeqSplitsNoPair"))
        self.assertNotEqual(cli("--matrix", checker=self.checker).returncode, 0)
        self.matrix.write_text(original)
        shutil.copyfile(TRACES / "raw-fallback.json", target)
        self.assertNotEqual(cli("--matrix", checker=self.checker).returncode, 0)


class TlcTests(unittest.TestCase):
    base = Case("JournalAtomicity", "JournalAtomicity.cfg", "PASS", "-", "1000")
    mutant = Case("JournalAtomicity", "M_JA_NonExclusiveCreate.cfg", "VIOLATION", "SingleWriter", "-")
    passed = ("Model checking completed. No error has been found.\n"
              "2100 states generated, 1,000 distinct states found, 0 states left on queue.\n")
    killed = ("Error: Invariant SingleWriter is violated.\n"
              "Error: The behavior up to this point is:\n"
              "4 states generated, 4 distinct states found, 2 states left on queue.\n")

    def setUp(self):
        state1, state2 = [1, {"writers": ["a"]}], [2, {"writers": ["a", "b"]}]
        action = {"name": "Contend", "location": {"module": "JournalAtomicity"}}
        self.trace = {"vars": ["writers"], "counterexample": {
            "state": [state1, state2], "action": [[state1, action, state2]]}}

    def test_base_needs_complete_search(self):
        self.assertEqual(verify(self.base, 0, self.passed, None), (1000, []))
        for log in ("", self.passed + "FAIL\n", self.passed.replace("1,000", "999"),
                    self.passed.replace("0 states left", "1 states left"), self.passed * 2):
            with self.assertRaises(ValueError):
                verify(self.base, 0, log, None)

    def test_named_kill_needs_matching_error_and_exit(self):
        self.assertEqual(verify(self.mutant, 12, self.killed, self.trace), (4, ["Contend"]))
        for code, log in ((0, self.passed), (0, self.killed), (150, self.killed),
                          (12, self.killed.replace("SingleWriter", "LeaseAdmission")),
                          (12, self.killed + "Error: Deadlock reached.\n")):
            with self.assertRaises(ValueError):
                verify(self.mutant, code, log, self.trace)

    def test_missing_or_disconnected_witness(self):
        with self.assertRaises(ValueError):
            verify(self.mutant, 12, self.killed, None)
        self.trace["counterexample"]["action"][0][2] = [2, {"writers": []}]
        with self.assertRaises(ValueError):
            verify(self.mutant, 12, self.killed, self.trace)


if __name__ == "__main__":
    unittest.main()
