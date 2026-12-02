# Nine-case regression

C10 drives the installed binary through the existing real CLI and ACP cases. This is a compatibility control, not native-playback completion.

## Sub-features

- C10 is built. It requires the exact roster, every case PASS, per-case verdicts, and run-verdict and runner exit 0.
- Every forwarded POST is counted by the outer capture, including initial titles and retries.
- The wrapper preserves wire and native files before removing owned launch state.

## How to get to it (user point of view)

Run the five plain-turn controls and four native-search continuations on the configured proxy rows. Their prompts and assertions stay in the existing case files.

## Driving it with the runner

Preconditions: the profile's read-only redteam root, binary and source pin, proxy credential, redacted.invalid CA, at least 8 GiB free disk, and the shared 60-POST budget.

Run `python3 -B "$SKILL/scripts/verify.py" --checks C10 --source-commit 6cbd7e04 --budget-id U1 --label regression`. Read `checks/C10.json` and `redteam/run-verdict.json`.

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

For the break proof, pass a private `--config-patch` that sets `model/gpt-6.1-sol/max_completion_tokens` to 1. The first marker case must fail rather than report an incomplete answer as PASS. Omit the patch on the restored run and require all nine PASS again.

## Gotchas

- A generic runner exit 0 can include SKIP or other non-PASS statuses. C10 rejects those outcomes.
- The wrapper stops at the first non-PASS and writes SKIP verdicts for the remaining roster. It never treats that shortened run as VERIFIED.
- Do not replace missing cases, change their assertions, or count only a convenient subset.
- C10 does not cover cancellation, pending switches, or compaction.
