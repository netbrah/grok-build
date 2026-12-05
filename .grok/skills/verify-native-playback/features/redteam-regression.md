# Nine-case regression

C10 drives the installed binary through the existing real CLI and ACP cases. This is a compatibility control, not native-playback completion.

## Sub-features

- C10 is built. It requires the exact roster, every case PASS, per-case verdicts, and run-verdict and runner exit 0.
- Sol, Luna, and Terra also require parsed `defer_loading: true` tool fields and source-attributed client search call/output pairs in later requests. Instruction text cannot supply either witness.
- Every forwarded POST is counted by the outer capture, including initial titles and retries.
- The wrapper preserves wire and native files before removing owned launch state.

## How to get to it (user point of view)

Run the five plain-turn controls and four native-search continuations on the configured proxy rows. Their prompts and assertions stay in the existing case files.

## Driving it with the runner

Preconditions: the profile's read-only redteam root, binary and source pin, proxy credential, NetApp CA, at least 7 GiB free disk, and the shared U1 budget. The default cumulative cap remains 60. U1's recorded allowance requires `--unit-post-cap 178`; the per-run limit remains 60.

Run `python3 -B "$SKILL/scripts/verify.py" --checks C10 --source-commit 6cbd7e04 --budget-id U1 --unit-post-cap 178 --label regression`. Read `checks/C10.json` and `redteam/run-verdict.json`.

The required case order is the following.

1. `k5s6-smoke-sol`
2. `k5s6-smoke-opus`
3. `k5s6-smoke-qwen`
4. `k5s6-smoke-grok`
5. `k5s6-smoke-opus-searchon`
6. `k5s6-native-opus-2turn-v2`
7. `k5s6-native-sol-2turn`
8. `ts-native-luna-2turn`
9. `ts-native-terra61-2turn`

For the break proof, pass a private `--config-patch` that sets `model/gpt-6.1-sol/max_completion_tokens` to 1. Require C10 NOT VERIFIED, a failing Sol case, and parsed `max_output_tokens: 1` on that case's wire. The plain marker can still PASS. Omit the patch on the restored run and require the same nine PASS rows and parsed native evidence again.

## Gotchas

- A generic runner exit 0 can include SKIP or other non-PASS statuses. C10 rejects those outcomes.
- A client pair without a parsed deferred field reports NOT VERIFIED with reason `vacuous upstream predicate`. A substring in injected instructions cannot make a case VERIFIED.
- The wrapper stops at the first non-PASS and writes SKIP verdicts for the remaining roster. It never treats that shortened run as VERIFIED.
- Do not replace missing cases, change their assertions, or count only a convenient subset.
- Malformed reassembled SSE evidence makes the affected native case INCONCLUSIVE without changing its runner PASS. C10 is INCONCLUSIVE unless another checked predicate fails. Missing parsed predicates are null, not true. The skill does not repair corrupted redaction or silently substitute outer captures.
- C10 does not cover cancellation, pending switches, or compaction.
