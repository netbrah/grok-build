# verify-grok proof by environment

**All live verification recorded here belongs to the [proxy profile](profiles/proxy-redacted.invalid/README.md).** The [first-party template](profiles/first-party/README.md) is **UNVERIFIED-ON-THIS-MACHINE**. No direct-provider call, target-Mac verification, build, installation, operator-config edit or push is implied.

Machine-specific binary pins, code/case locations, hosts, CA, credential names and actual receipt paths live only in the profile files. The proxy JSON's `evidence_runs` keys below identify preserved receipts; its README indexes the source campaign drivers. The controller records the selected profile file/hash and actual resolved setup with each new run.

## Original cold proof: proxy

Receipt key: `evidence_runs.cold`; authored in the initial local skill commit.

- Executed init, doctor, three-turn native code journey, offline evidence, cleanup and another evidence/sweep check on the installed profile-pinned binary.
- Three completed primary 200 requests: two native turns, then the profile's Messages switch target. One metadata request and one title-only request were excluded, not counted as user turns.
- The first response reports two successful provider executions (`OUTCOME_OK`), each producing 5736396. All four code/result parts replay exactly on the second user turn, including IDs/signatures. Both follow-ups return 5736413.
- The switched wire contains no foreign native code/result/signature keys. The model returned the right number but falsely claimed no code had run; the captured execution outcomes contradict it. Narrative accuracy is not a proof oracle.
- Source-config/binary hashes stayed unchanged during that run. The owned temp root was removed and retained evidence stayed PASS.

The first launch failed before provider access because two aliases share a wire model across different APIs; backend-qualified routing fixed it. Its cleaned failure is `evidence_runs.cold_failed`.

## Deliberately broken scenario: proxy

Receipt key: `evidence_runs.broken_restored`.

- Removed native code execution only from a private row copy. The actual headless marker request returned complete HTTP 200 and the right marker, but the feature check exited 1, failing **only `codeExecution_declared`**.
- Restored the private row selection and used real `-c` continuation. The marker was recalled and declaration evidence returned PASS/exit 0.
- Cleanup removed temp state; failed/restored captures stayed separate and the restored evidence remained green.
- Exact nine-case preflight found all profile-declared files and recorded hashes; full execution was not run.

Across these cold/broken/restored journeys there were five primary inference POSTs and two title POSTs, with metadata GETs separately recorded.

## Baked rows/windows: proxy

Receipt key: `evidence_runs.baked`.

- Ran the real model list and ACP window menus/selections on the installed binary with both catalogue fallthrough endpoints disabled.
- PASS: eleven bundled IDs, folded aliases, all advertised defaults/menus and supported window selections. Zero inference POSTs; one metadata GET. Cleanup preserved the proof.
- The cleaned failed window attempt is `evidence_runs.baked_failed`: selections succeeded, but the initial oracle confused selection input `contextWindow` with displayed default `totalContextTokens`. The corrected source-grounded check then reran successfully.

## Profile-layer verification and remaining scope

The explicit proxy-profile launch, doctor, one marker drive, evidence, cleanup and post-cleanup evidence check ran successfully after the profile split. Receipt key: `evidence_runs.profile_layer`. One primary 200 POST returned the correct marker; one title POST and one metadata GET were separately accounted. The two-POST cap held, source config/binary stayed unchanged and proof survived removal of the owned temp root. No first-party request was made.

Fourteen deterministic offline helper tests pass, including first-party exclusive direct rows, required-key presence without network, no extra CA, two-POST limits, unverified-profile acknowledgment, and per-origin credential isolation. The template's offline doctor test uses fake key values and forbids network access; it does **not verify first-party service availability or the M4 Max**.

The full native-search/compaction wrapper journeys, plain-marker ACP switch and nine-case execution are inherited proxy recipes, not newly rerun batteries. Native code execution in the bake retains its prior proxy receipt; the fresh execution proof used the sanitized operator row. First-party light variants remain documented templates until adapted and executed on their target.

TUI, real fleet service mutations, inherited children, every retained model, filled-context capacity, arbitrary text/redacted-thinking fidelity, direct native-search parity and the wider product GATE remain unverified/out of scope. Profile separation prevents those omissions from being relabeled as success in another environment.
