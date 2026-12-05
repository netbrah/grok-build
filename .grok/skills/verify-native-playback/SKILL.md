---
name: verify-native-playback
description: Verify an installed Grok CLI and ACP binary on the live NetApp proxy. Use after native replay, cancellation, resume, model-switch, or compaction changes. C1, C10, and saved-evidence C4-trace are implemented; full lifecycle and TLC checks remain unbuilt.
---

# Verify native playback

Verify claims against the installed binary and captured proxy requests. Read [the feature map](features/README.md) first. A passing search response does not prove Selected playback.

## Launch

Use Python 3.11+, the installed binary, the read-only operator config, the NetApp CA, and `CODEX_LLM_PROXY_KEY`. Do not build or install a binary with this skill. Do not edit `~/.grok/config.toml`.

The proxy profile routes Qwen through NetApp and removes its private direct-on-prem auth mapping. It also sets `deferred_tools = "read_file"` on Sol, Luna, and Terra to request a real deferred tool declaration. These are private test-profile overrides, not runtime fallbacks. The other row settings remain unchanged. `environment.json` and each effective config record the overrides. The capture refuses every non-NetApp origin.

The installed `6cbd7e04` binary sends a parsed `read_file` tool definition with `defer_loading: true` on all three Responses rows under this profile. Their later requests contain paired client search items. The earlier morning assertion matched `defer_loading` only in injected instructions and is not deferral proof. Do not import ambient instructions to reproduce that false PASS.

For a stable multi-run comparison, pass `--config "$BASELINE_CONFIG"` using a private immutable config. A completed run's sanitized `seed.toml` is a safe baseline copy. Its hash must match the effective config you intend to restore. An external edit to the chosen source config makes cleanup INCONCLUSIVE; it does not justify editing the operator config.

The runner creates owned HOME, GROK_HOME, and working directories. ACP readiness requires successful initialization and session creation. Each case starts a new CLI or ACP process. Only the copied refprobe fixture executes tool calls. The runner enables `/always-approve on` through real ACP before those inert tool turns and retains `approval.json`. It binds the fixture as an executable command because the redteam config patcher accepts scalars, not argument lists.

From the `feat/verify-native-playback` worktree, run the cold baseline.

```sh
SKILL="$(git rev-parse --show-toplevel)/.grok/skills/verify-native-playback"
python3 -B "$SKILL/scripts/verify.py" --source-commit 6cbd7e04 --budget-id U1 --unit-post-cap 178 --label baseline
```

A fresh invocation starts new sessions, captures requests, writes verdicts, and cleans up. The installed `6cbd7e04` binary should give C1 NOT VERIFIED because its selector is Inactive. C10 reports its real result independently. The overall exit is therefore 1 even when C10 passes.

## Doctor

C1 records the binary path, SHA-256, version stamp, resolved source commit and Git tree, source config hash, effective private config hashes, rows under test, CA hash, and isolation checks. The source pairing uses the embedded version stamp. It is not an independent build receipt.

C1 uses the Opus case's actual second-turn Messages request and copied native session files. A converted `tool_use` and `tool_result` pair with the provider's search ID proves Inactive. An unconverted pair, matching durable native blocks and an authority file, is the U1 Selected observation. Passive `native_history` files alone prove neither selection nor lifecycle safety.

Only an observed Selected on the intended row can make C1 VERIFIED. Missing search shape, replay, or state gives INCONCLUSIVE. Wrong identity or observed Inactive gives NOT VERIFIED. To drive only doctor, use `--checks C1`; it runs that one real two-turn case. Do not repeat C1 beside C10 in separate invocations.

For a new installed candidate, pass `--binary`, `--source-commit`, `--expected-version`, and `--expected-sha256`. Do not change the profile pin merely to turn a wrong binary green.

## Drive

C10 uses the unchanged read-only runner at `/Users/palanisd/Projects/upstream/wt/grok-build-responses/smoke/redteam/run.py`. The exact [regression roster](features/redteam-regression.md) is fixed in the entry point and checked against the profile.

```sh
python3 -B "$SKILL/scripts/verify.py" --checks C10 --source-commit 6cbd7e04 --budget-id U1 --unit-post-cap 178 --label regression
```

C10 requires nine PASS rows in the runner's canonical case-ID report order, nine matching final-attempt PASS verdicts, `run-verdict.json` exit 0 with nine total and nine passes, and runner exit 0. Attempt 1 lives at the case root; later attempts live in `attempt-N/`. C10 selects the highest numeric attempt and requires its verdict to match the canonical report row. Parsed native-search evidence must come from that final attempt. Sol, Luna, and Terra also need parsed `tools[]` definitions with JSON boolean `defer_loading: true` and paired client `tool_search_call`/`tool_search_output` items in later `input[]` arrays. Each pair must use the same nonempty `call_id`, order the call before its output, and follow its originating completed HTTP-200 response. Text in instructions, descriptions, or parameter schemas is not evidence.

Execution still uses the profile's smoke-first order. A skipped, vacuous, blocked, missing, or inconclusive row cannot pass. A client pair without the required deferred tool field reports NOT VERIFIED with reason `vacuous upstream predicate`, even if the upstream grep reports PASS. The wrapper stops after the first upstream non-PASS to conserve calls and persists SKIP verdicts for the rest.

To recover an interrupted baseline without spending the same smoke POSTs twice, add `--resume-smokes-from "$PREVIOUS_RUN"`. Only the first five completed PASS smoke controls can be carried forward. Binary, version, source and private config hashes, runner hash, case hashes, patches, and artifact hashes must match. Private mutations and C1-only runs cannot use recovery. The four native cases always run fresh. `smoke-carry.json` and `carry-source-commands.json` name the source proofs. This recovery does not verify native session resume.

For the scratch-break proof, create a private JSON file with `{"model/gpt-6.1-sol/max_completion_tokens": 1}`. Pass it as `--config-patch "$PATCH" --label scratch-break`. C10 must report NOT VERIFIED with an attributable Sol case failure and parsed `max_output_tokens: 1` on its wire. The plain Sol marker can still PASS; it is not the whole C10 predicate. The override applies after the case's private config patch and changes no source case or operator config. Run C10 again without the patch and with the immutable baseline config to require the same nine PASS rows and parsed evidence.

The shared ledger is `$HOME/k5s6-verification-evidence/budgets/U1.json`. Reuse `--budget-id U1` for every U1 arm. The default cumulative cap remains 60 forwarded POST attempts, including titles, retries, and side calls. The coordinator's recorded U1 ruling authorizes 178 cumulatively while preserving the inherited 78 reservations and original `limit` field. Pass `--unit-post-cap 178` explicitly to use that allowance. A custom cap without a matching `rulings[]` entry fails before forwarding. `--max-posts` remains a separate per-run limit of at most 60 and cannot raise the unit cap.

The capture reserves each attempt durably before forwarding. Interrupted reservations remain consumed. Never reset the ledger or switch budget IDs to continue U1. An exhausted unit needs new operator authorization.

The runner checks `/System/Volumes/Data` before live calls and refuses them below 7 GiB free. All inference goes through the real CLI or ACP and the NetApp origin. It never sends hand-built inference requests.

## C4-trace saved evidence

Read [the trace check](features/trace-conformance.md) for the model scope and synthetic breaks. Run C4-trace separately from live checks.

```sh
python3 -B "$SKILL/scripts/verify.py" --checks C4-trace --evidence-run "$RUN"
```

This branch reads saved artifacts and prints JSON. It creates no run or budget reservation and makes no provider calls. Unknown observations remain UNKNOWN. Skipped sessions, sessions without history, and sessions with malformed reassembled SSE events return per-session UNKNOWN with a reason; other sessions are still checked. Capture errors name the file and JSON offset without quoting payloads. A checked failure makes C4-trace NOT VERIFIED. Otherwise, any UNKNOWN or incomplete check makes it INCONCLUSIVE. VERIFIED requires every session to pass. The break proof reports unavailable captured mutation evidence as UNKNOWN instead of aborting.

VERIFIED means that the model accepts the observed projection and its observed invariants hold. It does not close the full formal C4 check or Selected-mode lifecycle coverage.

## Evidence

Every live invocation writes to the real login HOME's `k5s6-verification-evidence/<UTC-run-id>/`. The runner resolves that HOME before isolation. Directories are 0700 and files are 0600. Evidence is never written inside a Cargo target, temporary HOME, or Git checkout.

Read `summary.json`, `checks/C1.json`, and `checks/C10.json`. C10's `cases` records each case's attempt count, final attempt number, and every attempt's status, outcome, and captured HTTP status counts. `retried_cases` lists cases with more than one attempt; a final PASS remains PASS even after an earlier failure. These records appear in both `checks/C10.json` and `summary.json` under `checks.C10`. C10's `native_cases` records parsed tool positions, request hashes, and source-attributed client pair witnesses for each Responses row. `commands.json` records commands, process IDs, and exit codes without environment values. `roster.json` pins the read-only runner and cases. `effective-configs.json` records each case's rows and config hash. `redteam/` has the runner's request/response, action, and case verdict files. `wire/` has the outer capture's paired bytes and receipts.

`native-snapshots.json` and `cleanup-native-snapshots.json` identify copied `native_history` files and `pending_switch_projection` files when present. Native files retain their exact bytes unless credential redaction is required. Redacted or missing native evidence cannot establish Selected. `artifact-survival.json` compares file hashes before and after cleanup.

Each selected check returns VERIFIED, NOT VERIFIED, or INCONCLUSIVE. Overall VERIFIED requires every selected check to be VERIFIED. Only that outcome exits 0. C2 through C9 remain unbuilt and return INCONCLUSIVE if selected. C4-trace is the separate saved-evidence check above, not full TLC verification. C10 alone makes only a regression claim.

Run both required sweeps before sharing evidence.

```sh
grep -rEil '(^|[^a-z0-9])sk[-_][a-z0-9_-]{16,}' "$RUN"
k="${CODEX_LLM_PROXY_KEY:?unset}"; grep -rlF -f <(printf '%s\n' "$k") "$RUN"
```

No listed files and grep exit 1 mean no hits. Exit 2 means the sweep failed. The runner also sweeps all secret-named environment values and removes auth-prefix fields. Never print credentials, auth-prefix fields, or whole captures.

## Cleanup

Cleanup terminates only owned processes. It copies native state before removing owned case homes and the launch helper's temporary directories. Captures, verdicts, config copies, and native snapshots survive. Cleanup or hash-survival failure makes the run INCONCLUSIVE. Do not delete receipts.

## Helpers

`scripts/verify.py` is the one supported entry point. It is executable and uses only Python's standard library. The internal helpers and inert fixtures are reused from `verify-grok@f8ba7f6e`. [provenance.json](provenance.json) records every source path and hash. The adaptations preserve search-variant config, emit redteam-compatible TOML keys, preserve native bytes during redaction, and assemble fragmented Messages tool input.

Run the deterministic checks without live calls.

```sh
python3 -B "$SKILL/tests/test_verify.py"
python3 -B "$SKILL/tests/test_trace.py"
```

## README

U1 and C4-trace do not close cancellation, resume repair, pending switches, side-call projection, compaction, full protected-byte fidelity, native accounting, the complete TLC roster, Cargo units, or the final GATE. C4-trace checks only observed trace conformance and its observable invariants. Read the feature files before claiming broader checks. Use `/maintain-verification-skill` when the CLI, runner, row policy, or feature map changes.

Authoring status and evidence are recorded in `U1-REPORT.md` and `U2-REPORT.md` in the K5/S6 completion plan directory. An unqualified profile or a baseline NOT VERIFIED does not close K5/S6 activation.
