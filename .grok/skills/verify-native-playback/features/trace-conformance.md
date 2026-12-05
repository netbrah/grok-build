# Saved-evidence trace conformance

## Sub-features

- C4-trace checks each saved session independently against the formal bot's `NativePlayback` turn/switch relation.
- The adapter derives Inactive D2 or Selected raw replay from a later parsed request. A search call in a response establishes `searched`, not replay mode.
- Unknown observations remain `UNKNOWN` and do not constrain model reachability. They remain missing lifecycle coverage.
- Separate predicates check known replay safety, cancellation markers, pending-switch outcomes, protected byte hashes, duplicate results, and referenced native blobs.
- The wrapper requires a completed, matching checker receipt. Printed FAIL, including FAIL with exit zero, is NOT VERIFIED.
- Non-2xx POST attempts without SSE are recorded as `transport_retries`, not model turns or outer attribution candidates. Each session reports the count, HTTP status counts, and request indices. The C4 summary also lists retries by session.
- A later completed 2xx stream resolves failed attempts with the same path and request-body hash. Exhausted primary requests and unterminated 2xx streams remain incomplete evidence. The existing HTTP-200 wire invariant is unchanged.

## How to get to it (user POV)

Use a completed U1 evidence directory with its paired inner and outer wire files, `roster.json`, `summary.json`, effective case configs, and copied sessions. No new binary, credentials, provider calls, or Java runtime are needed for C4-trace.

The offline branch does not initialize a live run, read the operator config, reserve POSTs, or change the saved evidence. It prints JSON. Retain that output where your task permits evidence writes.

## Driving it with the runner

Run the supported entry point on a saved run.

```sh
python3 -B "$SKILL/scripts/verify.py" --checks C4-trace --evidence-run "$RUN"
```

The default model configuration is `constInactive` with `demote`, matching the U1 production baseline. Use an explicit `--trace-mode perRow` only when that is the model configuration you intend to test. The result describes the captured observation projection, not an activating selector.

Export one checker-compatible trace or the whole run bundle.

```sh
python3 -B "$SKILL/helpers/trace_adapter.py" "$RUN" --case k5s6-native-opus-2turn-v2
python3 -B "$SKILL/helpers/trace_adapter.py" "$RUN"
```

Check a saved single trace. The `kind` field must identify synthetic scenarios as `synthetic`.

```sh
python3 -B "$SKILL/scripts/verify.py" --checks C4-trace --trace-file "$TRACE"
```

Rerun the six break/restore proofs without changing either source run.

```sh
python3 -B "$SKILL/tests/prove_trace_breaks.py" "$COLD_RUN" "$RESTORED_RUN"
```

Compare the Python evaluator with the pinned stored formal controls. This command reads Git objects and does not run TLC.

```sh
python3 -B "$SKILL/tests/check_formal_controls.py" --repository /Users/palanisd/Projects/upstream/wt/grok-ship-native
```

Run deterministic tests without saved live artifacts.

```sh
python3 -B "$SKILL/tests/test_verify.py"
python3 -B "$SKILL/tests/test_trace.py"
```

## Gotchas

The original `check_trace.py` invokes Java/TLC. U2 vendors it with an explicit `--python` backend. That backend evaluates the same bounded observable turn/switch relation with split history, inactive projection enabled, and side calls off. The original checker constrains only turn and switch operations. Its compaction and side-call model actions are not part of this trace relation.

`provenance.json` records the original checker ref, path, SHA-256, local hash, and every adaptation. `NativePlayback.tla` is copied byte-for-byte. The Python evaluator matches all 84 stored conformance outcomes. Those controls do not prove all TLA+ invariants or replace fresh TLC runs on the final transcription.

Conformance means some model execution matches the observed trace. It is not a safety verdict by itself. For example, the unsafe `leave` policy can accept a mixed trace while C4-trace rejects its known safety violation.

U1 captures no cancellation, pending switch, ordered persistence acknowledgment, or Messages signature. Those four breaks use labeled synthetic predicate scenarios. Duplicate-result and missing-blob proofs mutate copied real Inactive traces. Passive native blobs exist in both U1 runs. Their existence does not imply Selected replay.

`Completed` is a native group state. The cancellation model's `grp` domain contains only `live` and `abandoned`, so the adapter records native `Completed` separately and leaves that model field UNKNOWN. An Accepted response is not a Completed group.

C4-trace does not prove the complete TLC roster, hidden write interleavings, reload/registration transitions, side-call parent isolation, compaction, signature cryptography, or full Selected-mode byte fidelity. C4 remains the unbuilt full formal check. Later activation needs captured Selected requests and ordered lifecycle/switch evidence, plus the formal bot's fresh TLC receipts.
