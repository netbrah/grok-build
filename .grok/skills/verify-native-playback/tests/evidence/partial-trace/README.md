# Partial-run C4-trace verification

Goal: check existing sessions when a redteam run stops early, and report missing sessions as UNKNOWN.

Base: `9a11b59f`, branch `feat/verify-native-playback`.

All commands ran from `.grok/skills/verify-native-playback/` with Python 3.14. No provider calls, Cargo commands, or evidence-source writes occurred.

## Test-first evidence

- [red.log](red.log): the first five regression tests failed before the fix, exit 1. Four errors and one failure reproduce the missing `chat_history.jsonl` abort and absent session verdicts.
- [witness-red.log](witness-red.log): a sixth test failed before the mutation-witness guard, exit 1. It reproduces the break proof's `IndexError` when the failed Opus session has no result IDs.
- [green.log](green.log): all six new tests passed, exit 0.
- [suite.log](suite.log): all 52 offline tests passed, exit 0.
- [restore-red.log](restore-red.log): restoring the three changed Python files to HEAD made the six tests fail again, exit 1, with four errors and two failures.
- [restore-green.log](restore-green.log): restoring the fix made all six tests pass again, exit 0.

Test class: `test_partial_trace.PartialTraceVerification`.

1. `test_pr36_skipped_sessions_are_unknown`
2. `test_missing_case_directory_is_unknown`
3. `test_existing_session_is_checked_beside_unknown`
4. `test_checked_failure_wins_over_unknown`
5. `test_break_proof_without_captured_session_does_not_abort`
6. `test_break_proof_without_mutation_evidence_does_not_abort`

The focused command was `TMPDIR="$PWD/tests/.private-tmp" python3 -B -m unittest discover -s tests -p 'test_partial_trace.py'`.

The whole-suite command was `TMPDIR="$PWD/tests/.private-tmp" python3 -B -m unittest discover -s tests -p 'test_*.py'`. The temporary directory was private, mode 0700.

## Saved evidence results

The C4 command was `python3 -B scripts/verify.py --checks C4-trace --evidence-run "$RUN"`, with default `constInactive` and `demote`.

| Evidence run | C4-trace | Exit | Per-session results |
| --- | --- | --- | --- |
| `/Users/palanisd/k5s6-verification-evidence/PR36-bef53719-20261204T011340Z/live-run` | INCONCLUSIVE | 1 | Five smoke sessions VERIFIED; failed Opus session INCONCLUSIVE; three skipped Responses sessions UNKNOWN |
| `/Users/palanisd/k5s6-verification-evidence/20261203T205216.434762Z-U3-d722f53e` | VERIFIED | 0 | All nine sessions VERIFIED |

Full JSON receipts: [pr36-c4.json](pr36-c4.json) and [u3-c4.json](u3-c4.json). Both commands had empty stderr and forwarded zero POSTs. PR36 no longer aborts adaptation. Its failed Opus session still has an incomplete checker receipt; this change does not relabel that missing evidence as PASS or FAIL.

The proof command was `python3 -B tests/prove_trace_breaks.py "$RUN"`.

- PR36 returned NOT VERIFIED, exit 1, with empty stderr. All four synthetic breaks failed and restored. The two captured breaks returned UNKNOWN with missing-witness reasons.
- U3 returned VERIFIED, exit 0, with empty stderr. All six breaks failed and restored.

The fixtures and verification artifacts passed the skill's credential-shape and secret-named environment literal sweep with zero hits. `git diff --check` passed. The local `/deslop` skill was unavailable; the implementation diff was inspected directly before commit.
