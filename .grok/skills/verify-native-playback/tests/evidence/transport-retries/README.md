# C4 transport retry verification

C4 must not treat retried non-SSE HTTP failures as incomplete model turns. The adapter excludes failed inner attempts and failed outer attribution candidates. It reports `transport_retries` in each adapted session, each checked session, and the C4 summary. Retry records contain `count`, `status_counts`, and `request_indices`.

Primary requests are matched by path and request-body hash. A later stream attempt removes its failed-transport bookkeeping. An unterminated stream still adds incomplete evidence. A primary request with only transport failures remains INCONCLUSIVE with an explicit reason. Failed side sends are counted but do not become turns.

## Regression evidence

- `red.log` records eight failing initial tests before the fix.
- `witness-red.log` records the ambiguity reproduced with duplicate failed outer requests.
- `green.log` records all eight transport tests passing.
- `restore-red.log` records the final tests failing against base `53d8b7a4`, including `test_sol_retries_are_visible_without_model_turns`.
- `restore-green.log` records all eight tests passing after exact fixed bytes were restored.
- `suite.log` records all 73 offline tests passing.
- `restore_check.py` repeats the base/fix counterfactual with restoration in `finally`.

The tests cover successful retries, exhausted retries, a different unrecovered request, incomplete HTTP 200, completed HTTP 201, HTTP-error SSE, empty SSE, and failed side sends. Completed HTTP 201 is a complete adapter turn but still fails the unchanged `CapturedWire.HTTP200` invariant.

The full suite command was:

`TMPDIR="$SKILL/tests/evidence/transport-retries/tmp" python3 -B -m unittest discover -s tests -p 'test_*.py'`

The temporary directory had mode 0700. No providers or cargo were used. The saved-run evaluator blocks socket connections with `unittest.mock.patch`.

## PR #36 first combined run

`pr36-c4.json` contains the full offline C4 receipt for:
`/Users/palanisd/k5s6-verification-evidence/PR36-4adb4a24-final-20261205T162930Z/live/20261205T163728.699859Z-PR36-4adb4a24-final`

| Session | C4 verdict | Transport retries |
| --- | --- | --- |
| k5s6-smoke-sol | VERIFIED | 12 HTTP 502, request indices 2 through 13 |
| k5s6-smoke-opus | VERIFIED | 0 |
| k5s6-smoke-qwen | VERIFIED | 0 |
| k5s6-smoke-grok | VERIFIED | 0 |
| k5s6-smoke-opus-searchon | VERIFIED | 0 |
| k5s6-native-opus-2turn-v2 | VERIFIED | 0 |
| k5s6-native-sol-2turn | VERIFIED | 0 |
| ts-native-luna-2turn | UNKNOWN | Masked capture is unchanged |
| ts-native-terra61-2turn | VERIFIED | 0 |

The combined C4 verdict remains INCONCLUSIVE because Luna is UNKNOWN. Sol's completed response at request index 14 now supplies the only primary turn for its retry sequence.

## U3

`u3-c4.json` contains the full offline receipt for:
`/Users/palanisd/k5s6-verification-evidence/20261203T205216.434762Z-U3-d722f53e`

U3 remains VERIFIED. All nine sessions are VERIFIED with zero transport retries. Replay invariants, the NativePlayback model, and its mapping are unchanged apart from excluding failed transport attempts.

Rerun either capture with:
`python3 -B tests/evidence/sse/reevaluate.py --trace-only "$RUN"`

The fixture and new evidence passed the raw-key sweep and literal environment-secret sweep. The required literal `CODEX_LLM_PROXY_KEY` fixture sweep returned no files. The saved captures were not modified.
