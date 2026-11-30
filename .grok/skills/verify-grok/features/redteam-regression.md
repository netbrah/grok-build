# Nine-case redteam regression

A user runs the existing ACP/headless regression harness against the installed binary and retains a per-case report rather than trusting a single aggregate count.

## Sub-features

- `regression-roster`: exactly the requested nine cases are present at the selected case root.
- `regression-live`: every case runs through `run.py` on the pinned installed binary with wire capture.
- `regression-evidence`: independent case verdicts, retries/budget/errors, binary identity and credential sweeps survive cleanup.

## How to get to it (user POV)

Run the repo's `smoke/redteam/run.py` with explicit `--bin`, case IDs, bounded `--budget` and CA settings. The adapter packages the same runner while fixing only host-dependent cwd/fixture paths.

## Driving it with verify-grok

Preconditions: a new default/refprobe run, correct external `--redteam-root`, doctor PASS, and authorization for the larger live battery. It is not part of the small cold proof.

- **Preflight.** Run `python3 -B "$VERIFY" redteam --run "$RUN"`. It records hashes and fails on any missing case. This checkout alone lacks eight of the nine case files; on the origin Mac select `grok-build-responses/smoke/redteam` as documented in Launch.
- **Execute.** Run `python3 -B "$VERIFY" redteam --run "$RUN" --execute --budget 80`. The exact roster is `k5s6-smoke-sol`, `k5s6-smoke-opus`, `k5s6-smoke-qwen`, `k5s6-smoke-grok`, `k5s6-smoke-opus-searchon`, `k5s6-native-opus-2turn-v2`, `k5s6-native-sol-2turn`, `ts-native-luna-2turn`, `ts-native-terra61-2turn`.
- **Prove.** Inspect `$RUN/redteam/report.json`, the run verdict and all nine case `verdict.json` files. Require nine actual PASS results, recorded binary hash, usable wire evidence and zero unexplained retry/killed/blocked/no-evidence rows. Run `python3 -B "$VERIFY" sweep "$RUN"`, then cleanup. Do not replace the case verdicts with the generic primary checker.

## Gotchas

- The source worktree and case worktree differ. A missing case is a blocker; never silently pick a similarly named case or run a truncated set.
- This roster contains no Gemini case; the Gemini feature has its own native path-aware recorder.
- The exact nine-case battery ran on e5a5ce0f with PASS 9/9 and 30 model calls in `CATALOGUE-FLIP-r1.md`, report `smoke/redteam/report/catalogue-e5a5ce0f-20261130T015326Z` in the coordinator worktree. That receipt is inherited; this generation's budget does not rerun it.
- On fleet hosts use their provisioned config/CA and a supplied case tree. No direct-provider, UI, deployment or full Cargo GATE claim is made.
