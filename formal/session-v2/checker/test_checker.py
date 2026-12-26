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

    def test_empty_intermediate_lease_gen_needs_proof(self):
        name = "empty-intermediate-lease-gen"
        self.assertEqual(check(TRACES / f"{name}.json"), "-")

        def missing_reservation(events):
            del events[4:6]
            del events[5:]

        self.assertEqual(check(self.change(name, missing_reservation)), "EmptyIntermediateLeaseGen")
        self.assertEqual(check(TRACES / "late-torn-header.json"), "EmptyIntermediateLeaseGen")

    def test_skipped_valid_header_is_not_a_gap(self):
        def skip(events):
            events.pop()
            events[-1]["cut"] = events[5]["cut"]

        name = "lease-only-predecessor"
        self.assertEqual(check(TRACES / f"{name}.json"), "-")
        self.assertEqual(check(self.change(name, skip)), "EmptyIntermediateLeaseGen")

    def test_each_cut_field_is_checked_against_accepted_tail(self):
        for key, value in (("prev_gen", 1), ("prev_writer_uuid", "u1"),
                           ("accepted_through_seq", 5), ("accepted_through_in_band_seq", 4),
                           ("accepted_tail_crc32c", 205)):
            def damage(events):
                del events[10:]
                events[-1]["cut"][key] = value

            with self.subTest(field=key):
                expected = "EmptyIntermediateLeaseGen" if key == "prev_gen" else "DamagedSealRejected"
                self.assertEqual(check(self.change("late-frame-sealed", damage)), expected)

    def test_cut_requires_all_five_fields(self):
        def remove_counter(events):
            del events[-2]["cut"]["accepted_through_in_band_seq"]
        with self.assertRaises(ValueError):
            check(self.change("non-driver-tags", remove_counter))

    def test_corruption_is_fatal_only_inside_the_cut(self):
        def damage(events):
            del events[3:]
            events[-1]["computed_crc"] = 0

        self.assertEqual(check(self.change("late-frame-sealed", damage)), "DamagedSealRejected")
        path = self.change("late-frame-sealed", lambda e: e[-2].update(body=None))
        self.assertEqual(check(path), "-")

    def test_a_fence_cannot_hide_damage_inside_the_accepted_prefix(self):
        def replace_tail(events):
            events.pop()
            events[-1]["seq"] = 4

        path = self.change("late-frame-sealed", replace_tail)
        self.assertEqual(check(path), "DamagedSealRejected")

    def test_release_allows_takeover_without_a_crash(self):
        def release(events):
            del events[4]
            events[3].update(body={"kind": "LeaseReleased"}, out_of_band=False)
            events[5]["cut"]["accepted_through_in_band_seq"] = 2
        self.assertEqual(check(self.change("non-driver-tags", release)), "-")

    def test_reservation_does_not_authorize_frames(self):
        def no_header(events):
            del events[3:]
            del events[1]
        self.assertEqual(check(self.change("non-driver-tags", no_header)), "SingleWriter")

    def test_out_of_band_is_a_closed_list(self):
        for tag in ("StepSettled", "StepProgressCheckpointed", "StateDocUpdated", "TxBatch",
                    "BranchHeadMoved", "ToolResult", "Unknown"):
            def mark(events):
                del events[3:]
                events[-1]["body"]["kind"] = tag
            with self.subTest(tag=tag):
                self.assertEqual(check(self.change("non-driver-tags", mark)), "DriverTransitionsInBand")

    def test_two_pending_calls_survive_two_crashes(self):
        name = "two-calls-two-crashes"
        self.assertEqual(check(TRACES / f"{name}.json"), "-")
        for change in ({"ordinal": 1}, {"ordinal": 2}, {"entry": 2}, {"interrupted": False}):
            def corrupt_second_result(events):
                del events[11:]
                events[-1]["body"].update(change)
            with self.subTest(change=change):
                path = self.change(name, corrupt_second_result)
                self.assertEqual(check(path), "UnansweredCallRecoveredOnce")

    def test_pending_call_blocks_new_work_and_rewind(self):
        for name in ("pending-work", "pending-rewind"):
            with self.subTest(name=name):
                self.assertEqual(check(TRACES / f"{name}.json"), "UnansweredCallRecoveredOnce")

    def test_rewind_scopes_bindings_results_loads_and_overlays(self):
        for key in ("bindings", "results", "loads", "overlays"):
            def leak(events):
                events.pop()
                events[-1][key][0][0] = 1
            with self.subTest(key=key):
                self.assertEqual(check(self.change("active-branch", leak)), "ActiveBranchOwnership")

    def test_switch_cannot_keep_remote_cursor_on_local_summary(self):
        def stale_cursor(events):
            events[-1]["through"] = 40
        self.assertEqual(check(self.change("summary-fallback", stale_cursor)),
                         "CrossProviderCompactionReadableFallback")

    def test_rewind_positional_reuse_must_preserve_the_new_turn(self):
        self.assertEqual(check(TRACES / "compaction-rewind.json"), "-")
        for blob, through in (("summary", 10), ("branch", 90), ("opaque", 90), ("branch", 70)):
            def reuse(events):
                events[-1].update(blob=blob, through=through, tail=[])
            with self.subTest(blob=blob, through=through):
                self.assertEqual(check(self.change("compaction-rewind", reuse)),
                                 "CrossProviderCompactionReadableFallback")

    def test_canonical_and_native_cursors_close_pairs_independently(self):
        name = "compaction-restore"
        self.assertEqual(check(TRACES / f"{name}.json"), "-")
        for blob in ("split", "opaque"):
            def use_split_cursor(events):
                if blob == "split":
                    del events[-2:]
                events[-1].update(blob=blob, through=30, tail=[40, 20, 60])
            with self.subTest(blob=blob):
                self.assertEqual(check(self.change(name, use_split_cursor)),
                                 "CrossProviderCompactionReadableFallback")

    def test_stale_compaction_cannot_publish(self):
        for index, reason in ((5, "head restored"), (8, "append"), (11, "rewrite"), (14, "stop")):
            def publish(events):
                del events[index + 1:]
                events[-1]["published"] = True
            with self.subTest(change=reason):
                expected = "CancelledAttemptCannotPublish" if reason == "stop" else "PublishedFromCurrentSnapshot"
                self.assertEqual(check(self.change("compaction-fenced", publish)), expected)

    def test_opaque_compaction_requires_full_affinity(self):
        for key, value in (("provider_id", "proxy"), ("wire", "Chat"), ("wire_model_id", "other"),
                           ("account_scope", "other"), ("endpoint_origin", "other"),
                           ("enc_affinity_pin", "other"), ("responses_framing", "lite"),
                           ("thinking_enabled", False), ("replay_affecting_betas", ["x"])):
            def change_target(events):
                del events[10:]
                events[-1]["target_affinity"][key] = value
            with self.subTest(field=key):
                self.assertEqual(check(self.change("compaction-affinity", change_target)),
                                 "CrossProviderCompactionReadableFallback")

    def test_http_headers_never_commit_overlays(self):
        for status in (200, 201, 400, 401, 503):
            with self.subTest(status=status):
                path = self.change("failed-retry-overlay", lambda e: e[1].update(http=status))
                self.assertEqual(check(path), "NoOverlayOnFailedRetry")

        def missing_terminal(events):
            del events[2:]
        with self.assertRaises(ValueError):
            check(self.change("retry-target", missing_terminal))

    def test_http_200_then_eof_failure_or_cancel_never_commits(self):
        for outcome in ("eof", "response.failed", "cancelled"):
            def fail_stream(events):
                del events[3:]
                events[-1]["outcome"] = outcome
            with self.subTest(outcome=outcome):
                self.assertEqual(check(self.change("retry-target", fail_stream)), "NoOverlayOnFailedRetry")

    def test_terminal_success_requires_same_attempt_head_and_binding(self):
        for key in ("attempt", "head", "target_affinity"):
            def mismatch(events):
                del events[3:]
                if key == "target_affinity":
                    events[-1][key]["enc_affinity_pin"] = "other"
                else:
                    events[-1][key] += 1
            with self.subTest(field=key):
                self.assertEqual(check(self.change("retry-target", mismatch)), "NoOverlayOnFailedRetry")

    def test_third_retry_retains_both_prior_suppressions(self):
        def forget(events):
            events.pop()
            events[-1]["overlays"].pop(0)
        for suffix in ("eof", "failed", "cancelled"):
            with self.subTest(outcome=suffix):
                name = f"retry-{suffix}"
                self.assertEqual(check(TRACES / f"{name}.json"), "-")
                self.assertEqual(check(self.change(name, forget)), "AcceptedSuppressionsRetained")

    def test_rejection_scoped_by_target(self):
        path = self.change("retry-target", lambda e: e[-1].update(sent=["a2"]))
        self.assertEqual(check(path), "SurgicalSigSuppressKeepsOtherTurns")

    def test_gemini_account_and_pin_are_independent(self):
        for key in ("account_scope", "enc_affinity_pin"):
            def change_target(events):
                del events[1:]
                events[0]["target_affinity"][key] = "different"
            with self.subTest(field=key):
                self.assertEqual(check(self.change("gemini-affinity", change_target)),
                                 "GeminiSignatureCompatible")

    def test_partial_affinity_is_malformed(self):
        for name in ("retry-target", "gemini-affinity", "compaction-affinity"):
            def remove_pin(events):
                target = next(e["target_affinity"] for e in events if "target_affinity" in e)
                del target["enc_affinity_pin"]
            with self.subTest(name=name), self.assertRaises(ValueError):
                check(self.change(name, remove_pin))

    def test_chat_41_and_gemini_65_rejected_on_both_halves(self):
        for wire, limit in (("Chat", 40), ("Messages", 64), ("GenerateContent", 64), ("Interactions", 64)):
            for key in ("x" * limit, "x" * (limit + 1), "a.b", "z\n", "é", "", "_-a7"):
                for half in ("both", "call", "result"):
                    def rename(events):
                        del events[2:]
                        events[-1]["target"] = wire
                        pair = events[-1]["pairs"][0]
                        if half == "both":
                            pair.update(call=key, result=key)
                        else:
                            pair[half] = key
                    with self.subTest(wire=wire, key=key, half=half):
                        expected = "ToolCallIdConformsToTargetRegex"
                        if key in ("x" * limit, "_-a7"):
                            expected = "-" if half == "both" else "ToolCallResultBijection"
                        self.assertEqual(check(self.change("profile-roundtrip", rename)), expected)

    def test_pairing_and_id_stability(self):
        for changed, expected in (({"result": "wrong"}, "ToolCallResultBijection"),
                                  ({"call": "new", "result": "new"}, "ToolCallAliasPrefixStable")):
            path = self.change("profile-roundtrip", lambda e: e[-1]["pairs"][0].update(changed))
            self.assertEqual(check(path), expected)

    def test_later_raw_id_cannot_steal_an_alias(self):
        def renumber(events):
            pairs = events[-1]["pairs"]
            pairs[0].update(call="c-2", result="c-2")
            pairs[1].update(call="c-1", result="c-1")
        self.assertEqual(check(TRACES / "stable-alias-collision.json"), "-")
        self.assertEqual(check(self.change("stable-alias-collision", renumber)), "ToolCallAliasPrefixStable")

    def test_reused_provider_ids_still_need_distinct_call_instances(self):
        with self.assertRaises(ValueError):
            check(self.change("stable-alias-collision", lambda e: e[3].update(ordinal=0)))

    def test_literal_pipe_requires_composite_provenance(self):
        def split(events):
            del events[1:]
            events[0]["provider_id"] = "a"
        self.assertEqual(check(self.change("literal-pipe", split)), "ToolCallIdSourceProvenance")
        with self.assertRaises(ValueError):
            check(self.change("literal-pipe", lambda e: e[0].update(composite=True)))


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

    def test_no_base_invariant_without_a_killing_mutant(self):
        base = self.root / "cfg" / "JournalAtomicity.cfg"
        base.write_text(base.read_text() + "    UncoveredInvariant\n")
        with self.assertRaisesRegex(ValueError, "missing mutant coverage"):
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


class StepExecutionTraceTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.path = Path(tmp.name) / "step-observation.json"

    def write(self, events):
        self.path.write_text(json.dumps({"model": "StepExecution", "events": events}))
        return self.path

    def test_step_execution_positive_and_negative_traces(self):
        for name in (
            "step-lifecycle-valid",
            "step-crash-recovery-valid",
            "step-deep-tree-recovery-valid",
            "step-workflow-replay-valid",
        ):
            self.assertEqual(check(TRACES / f"{name}.json"), "-")
        expected = {
            "step-exec-before-intent": "IntentAndAttemptBeforeEffect",
            "step-retry-never-on-recover": "NeverStepAtMostOnce",
            "step-unbounded-safe-crash": "SafeStepBoundedCrashRetries",
            "step-crash-interrupts-parked": "ParkedStepSurvivesCrashUninterrupted",
            "step-double-consume-signal": "SignalSingleUsePerStepKey",
            "step-late-result-after-recovery": "MemoizedResultStable",
            "step-lease-leaked-on-crash": "UnresolvedLeaseChargedOnRecover",
            "step-spawn-under-cancelling-parent": "NoChildSpawnUnderDrainingOrSettledParent",
            "step-settle-parent-with-live-child": "ChildCancellationBottomUp",
            "step-park-human-without-payload": "ParkedHumanInteractionHasPayload",
            "step-workflow-seq-drift": "WorkflowSeqDeterministicReplay",
            "step-workflow-lane-key-drift": "WorkflowSeqDeterministicReplay",
        }
        for name, invariant in expected.items():
            with self.subTest(name=name):
                self.assertEqual(check(TRACES / f"{name}.json"), invariant)

    def test_zero_blob_human_interaction_is_rejected(self):
        path = self.write([
            {"op": "config", "gen": 1, "max_crash_restarts": 2},
            {"op": "intend", "gen": 1, "step_id": "s1", "parent": None, "detached": False,
             "tool_safe": False, "caller_safe": False, "lease_id": None, "workflow": None},
            {"op": "attempt", "gen": 1, "step_id": "s1", "attempt_no": 1},
            {"op": "park", "gen": 1, "step_id": "s1", "reason": "HumanInteraction",
             "prompt_payload_blob": "0" * 64},
        ])
        self.assertEqual(check(path), "ParkedHumanInteractionHasPayload")

    def test_workflow_replay_mismatch_is_rejected(self):
        data = json.loads((TRACES / "step-workflow-replay-valid.json").read_text())
        data["events"][-1]["request_hash"] = "mutated"
        self.path.write_text(json.dumps(data))
        self.assertEqual(check(self.path), "WorkflowSeqDeterministicReplay")

    def test_double_keyed_replay_policy_requires_both_booleans(self):
        for tool_safe, caller_safe in ((False, False), (True, False), (False, True)):
            with self.subTest(tool_safe=tool_safe, caller_safe=caller_safe):
                path = self.write([
                    {"op": "config", "gen": 1, "max_crash_restarts": 2},
                    {"op": "intend", "gen": 1, "step_id": "s1", "parent": None, "detached": False,
                     "tool_safe": tool_safe, "caller_safe": caller_safe, "lease_id": None,
                     "workflow": None},
                    {"op": "attempt", "gen": 1, "step_id": "s1", "attempt_no": 1},
                    {"op": "recover", "gen": 2, "observed": {
                        "s1": {"state": "Intended", "outcome": None, "lease": "None", "crash_restarts": 0}
                    }},
                ])
                self.assertEqual(check(path), "NeverStepAtMostOnce")

    def test_safe_overflow_cannot_settle_parent_with_live_child_on_recover(self):
        path = self.write([
            {"op": "config", "gen": 1, "max_crash_restarts": 0},
            {"op": "intend", "gen": 1, "step_id": "p", "parent": None, "detached": False,
             "tool_safe": True, "caller_safe": True, "lease_id": None, "workflow": None},
            {"op": "attempt", "gen": 1, "step_id": "p", "attempt_no": 1},
            {"op": "intend", "gen": 1, "step_id": "c", "parent": "p", "detached": False,
             "tool_safe": False, "caller_safe": False, "lease_id": None, "workflow": None},
            {"op": "attempt", "gen": 1, "step_id": "c", "attempt_no": 1},
            {"op": "park", "gen": 1, "step_id": "c", "reason": "Timer", "prompt_payload_blob": None},
            {"op": "recover", "gen": 2, "observed": {
                "p": {"state": "Settled", "outcome": "RestartLimitExceeded", "lease": "None", "crash_restarts": 0},
                "c": {"state": "Parked", "outcome": None, "lease": "None", "crash_restarts": 0},
            }},
        ])
        self.assertEqual(check(path), "ChildCancellationBottomUp")

    def test_deep_tree_grandparent_settling_above_completing_child_is_rejected(self):
        data = json.loads((TRACES / "step-deep-tree-recovery-valid.json").read_text())
        data["events"] = data["events"][:9]
        data["events"][8]["observed"]["gp"]["state"] = "Settled"
        data["events"][8]["observed"]["gp"]["outcome"] = "Interrupted"
        self.path.write_text(json.dumps(data))
        self.assertEqual(check(self.path), "ChildCancellationBottomUp")

    def test_recover_rejects_bogus_state_transitions_and_cancel_after_settle(self):
        # Running Never cannot become Parked on recover.
        bad_park = self.write([
            {"op": "config", "gen": 1, "max_crash_restarts": 2},
            {"op": "intend", "gen": 1, "step_id": "s1", "parent": None, "detached": False,
             "tool_safe": False, "caller_safe": False, "lease_id": None, "workflow": None},
            {"op": "attempt", "gen": 1, "step_id": "s1", "attempt_no": 1},
            {"op": "recover", "gen": 2, "observed": {
                "s1": {"state": "Parked", "outcome": None, "lease": "None", "crash_restarts": 0},
            }},
        ])
        with self.assertRaises(ValueError):
            check(bad_park)

        # Intended step cannot silently settle or drop its lease on recover.
        bad_intended = self.write([
            {"op": "config", "gen": 1, "max_crash_restarts": 2},
            {"op": "intend", "gen": 1, "step_id": "s1", "parent": None, "detached": False,
             "tool_safe": False, "caller_safe": False, "lease_id": "L1", "workflow": None},
            {"op": "recover", "gen": 2, "observed": {
                "s1": {"state": "Settled", "outcome": "Succeeded", "lease": "None", "crash_restarts": 0},
            }},
        ])
        with self.assertRaises(ValueError):
            check(bad_intended)

        # Cancel on an already settled step is rejected.
        bad_cancel = self.write([
            {"op": "config", "gen": 1, "max_crash_restarts": 2},
            {"op": "intend", "gen": 1, "step_id": "s1", "parent": None, "detached": False,
             "tool_safe": False, "caller_safe": False, "lease_id": None, "workflow": None},
            {"op": "attempt", "gen": 1, "step_id": "s1", "attempt_no": 1},
            {"op": "settle", "gen": 1, "step_id": "s1", "outcome": "Succeeded"},
            {"op": "cancel", "gen": 1, "step_id": "s1", "out_of_band": True},
        ])
        with self.assertRaises(ValueError):
            check(bad_cancel)

    def test_safe_overflow_rejects_mutated_crash_restarts_on_recover(self):
        path = self.write([
            {"op": "config", "gen": 1, "max_crash_restarts": 2},
            {"op": "intend", "gen": 1, "step_id": "s1", "parent": None, "detached": False,
             "tool_safe": True, "caller_safe": True, "lease_id": None, "workflow": None},
            {"op": "attempt", "gen": 1, "step_id": "s1", "attempt_no": 1},
            {"op": "recover", "gen": 2, "observed": {
                "s1": {"state": "Intended", "outcome": None, "lease": "None", "crash_restarts": 1},
            }},
            {"op": "attempt", "gen": 2, "step_id": "s1", "attempt_no": 2},
            {"op": "recover", "gen": 3, "observed": {
                "s1": {"state": "Intended", "outcome": None, "lease": "None", "crash_restarts": 2},
            }},
            {"op": "attempt", "gen": 3, "step_id": "s1", "attempt_no": 3},
            {"op": "recover", "gen": 4, "observed": {
                "s1": {"state": "Settled", "outcome": "RestartLimitExceeded", "lease": "None", "crash_restarts": 0},
            }},
        ])
        with self.assertRaises(ValueError):
            check(path)


class SubagentTopologyTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.path = Path(self.temp.name) / "trace.json"

    def tearDown(self):
        self.temp.cleanup()

    def write(self, events):
        self.path.write_text(json.dumps({"model": "SubagentTopology", "events": events}))
        return self.path

    def test_cross_team_message_in_peer_mesh_is_rejected(self):
        path = self.write([
            {"op": "config", "topology": "PeerMesh", "max_depth": 2, "max_resident": 2, "root_team": "t1"},
            {"op": "spawn", "worker": "a1", "parent": "root", "plane": "Team", "team_scope": "t1", "cap_mode": "Write", "depth": 1, "has_team_tools": True, "group_id": None},
            {"op": "spawn", "worker": "a2", "parent": "root", "plane": "Team", "team_scope": "t2", "cap_mode": "Write", "depth": 1, "has_team_tools": True, "group_id": None},
            {"op": "send", "msg_id": "m1", "sender": "a1", "author_path": "/root/a1", "recipient": "a2", "team_scope": "t1", "plane": "Team"},
        ])
        self.assertEqual(check(path), "TopologyReachability")

    def test_reload_depth_bump_violates_zero_token_idle_park(self):
        path = self.write([
            {"op": "config", "topology": "HubAndSpoke", "max_depth": 2, "max_resident": 1, "root_team": "t1"},
            {"op": "spawn", "worker": "a1", "parent": "root", "plane": "Team", "team_scope": "t1", "cap_mode": "Write", "depth": 1, "has_team_tools": True, "group_id": None},
            {"op": "finish_turn", "worker": "a1"},
            {"op": "evict", "worker": "a1", "active_turns": 0, "dropped_msg_ids": []},
            {"op": "reload", "worker": "a1", "depth": 2, "cap_mode": "Write"},
        ])
        self.assertEqual(check(path), "ZeroTokenIdlePark")

    def test_reload_exceeding_residency_cap_violates_bound(self):
        path = self.write([
            {"op": "config", "topology": "HubAndSpoke", "max_depth": 2, "max_resident": 1, "root_team": "t1"},
            {"op": "spawn", "worker": "a1", "parent": "root", "plane": "Team", "team_scope": "t1", "cap_mode": "Write", "depth": 1, "has_team_tools": True, "group_id": None},
            {"op": "finish_turn", "worker": "a1"},
            {"op": "evict", "worker": "a1", "active_turns": 0, "dropped_msg_ids": []},
            {"op": "spawn", "worker": "a2", "parent": "root", "plane": "Team", "team_scope": "t1", "cap_mode": "Write", "depth": 1, "has_team_tools": True, "group_id": None},
            {"op": "reload", "worker": "a1", "depth": 1, "cap_mode": "Write"},
        ])
        self.assertEqual(check(path), "HubAndSpokeReachabilityAndResidencyBound")

    def test_teardown_with_unrejected_unread_mail_violates_no_silent_loss(self):
        path = self.write([
            {"op": "config", "topology": "HubAndSpoke", "max_depth": 2, "max_resident": 1, "root_team": "t1"},
            {"op": "spawn", "worker": "a1", "parent": "root", "plane": "Team", "team_scope": "t1", "cap_mode": "Write", "depth": 1, "has_team_tools": True, "group_id": None},
            {"op": "send", "msg_id": "m1", "sender": "root", "author_path": "/root", "recipient": "a1", "team_scope": "t1", "plane": "Team"},
            {"op": "complete", "worker": "a1", "journaled_lanes": ["a1"], "released_name": True, "rejected_msg_ids": [], "dropped_msg_ids": []},
        ])
        self.assertEqual(check(path), "NoSilentMailboxLoss")

    def test_leaked_reserved_name_on_teardown_violates_bounded_lifetime(self):
        path = self.write([
            {"op": "config", "topology": "HubAndSpoke", "max_depth": 2, "max_resident": 1, "root_team": "t1"},
            {"op": "spawn", "worker": "a1", "parent": "root", "plane": "Team", "team_scope": "t1", "cap_mode": "Write", "depth": 1, "has_team_tools": True, "group_id": None},
            {"op": "complete", "worker": "a1", "journaled_lanes": ["a1"], "released_name": False, "rejected_msg_ids": [], "dropped_msg_ids": []},
        ])
        self.assertEqual(check(path), "BoundedLifetimeAndTeardown")


if __name__ == "__main__":
    unittest.main()
