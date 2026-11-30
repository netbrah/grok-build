# Nine-case redteam regression

The full proxy battery runs the existing ACP/headless harness on the installed binary and keeps nine independent verdicts, not just an aggregate count.

## Sub-features

- `regression-roster`: exact requested files at the profile's case root.
- `regression-live`: real runner/binary path with wire capture.
- `regression-evidence`: per-case verdicts, budgets/retries, identity and cleanup.

## How to get to it (user POV)

Use the profile's `run.py`/case tree with explicit binary, bounded budget and trust setup. The helper fixes only owned cwd/fixture paths in memory.

## Driving it with verify-grok

Preconditions: proxy profile, fresh refprobe state, `$VERIFY_REDTEAM_ROOT` present, doctor PASS and separate authorization for the larger battery.

- **Preflight.** Run `python3 -B "$VERIFY" redteam --run "$RUN"`. The exact roster and case location are in the selected profile; hashes and missing-file failures are recorded without live calls.
- **Execute.** Run `python3 -B "$VERIFY" redteam --run "$RUN" --execute`. The profile supplies the authorized regression limit; a larger requested budget is refused.
- **Prove.** Inspect `$RUN/redteam/report.json`, run verdict and all nine case verdicts. Require actual PASS results, correct binary, usable wire evidence and no unexplained retry/killed/blocked/no-evidence rows. Sweep with `--profile "$PROFILE"`, then cleanup.
- **First-party lighter variant — UNVERIFIED.** Do not run the proxy roster. Use one direct-row marker turn from the Messages/Responses smoke recipes, at most two cheap POSTs including title/retry calls. This establishes only that selected protocol path, never nine-case parity or proxy capability claims.

## Gotchas

- Code and case trees are distinct profile paths. Missing cases cannot be replaced with similar names or a truncated set.
- The inherited exact roster, report and source receipts are indexed by the proxy profile; they do not establish upstream/direct-provider behavior.
- This battery has no native Gemini case. Gemini uses its dedicated path-aware proof.
- The first-party template explicitly disables regression execution; no deployment, product-build or wider GATE claim is made.
