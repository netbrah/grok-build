# Saved SSE grading regression

The goal is to grade saved captures without crashing on capture parsing.
Only the verify-native-playback skill changed. No providers, cargo, installs, or pushes were used.

## Root cause

The failing object is a 602-character Luna `response.output_item.added` payload, not a 490-character object.
JSON offset 490 is inside a malformed masking substitution in `encrypted_content`.
It is neither a split event nor joined events nor a truncated capture.
The redteam wiretap stores complete `frame_index` events without their blank-line delimiters.

PR36 run:
`/Users/palanisd/k5s6-verification-evidence/PR36-4adb4a24-final-20261205T162930Z/live/20261205T163728.699859Z-PR36-4adb4a24-final`.

The outer captures parse. The redteam copies contain genuinely malformed event JSON.
The skill preserves that capture finding rather than repairing ciphertext or silently substituting another capture.

## Exact capture evidence

Offsets below are zero-based bytes in the raw JSONL files. Record numbers are one-based.

| Capture relative to the PR36 run | Record | Record byte start | Error byte | Payload JSON offset | Payload characters |
| --- | --- | --- | --- | --- | --- |
| `redteam/ts-native-luna-2turn/wire/resp-006.jsonl` | 4 | 95433 | 95980 | 490 | 602 |
| `redteam/ts-native-terra61-2turn/wire/resp-002.jsonl` | 4 | 3733 | 4510 | 720 | 835 |

The Luna event is primary. The Terra event is a title response, so C4 does not treat it as a primary turn.

The current read-only runner uses `grok-build-responses/smoke/wiretap/wiretap.py`.
Its `scrub_frame` calls `json.loads` on the complete `data: ...` string.
That parse fails on the SSE prefix, so it falls back to `scrub_text`.
The `sk-shape` regex falsely matches part of random reasoning ciphertext.
`_mask_json` inserts an unescaped object into the existing JSON string.
This corrupts the capture, not the provider response.

For Luna, the unique matching outer response is `wire/req-0036.response`.
For Terra, it is `wire/req-0037.response`.
Their third SSE events parse before masking.
Calling the actual `scrub_frame(original_event, [])` reproduces each saved corrupt frame exactly.
The matches have lengths 965 and 735 and SHA-256 prefixes `2adc0f318fb2` and `c0cff6347910`, respectively.
No ciphertext was copied into this fixture or report.

The original C10 path is `regression_verdict` to `responses_observation` to `read_response` to `json.loads`.
The original C4 path is `adapt_run` to `adapt_case` to `streamed_response` to `json.loads`.
Both raise at Luna's JSON offset 490. [The full saved-run C10 traceback](baseline-pr36.log) was recaptured during the restore check.

## Fixture and fix

`../../fixtures/pr36-masked-sse.jsonl` contains only a status record and the failing Luna frame.
Every ciphertext character before the masking object is replaced with `X`, preserving length and JSON error offset 490.
The fixture passed both requested credential sweeps with exit 1 and no hits.

The shared parser reconstructs SSE before decoding JSON.
Raw chunk records concatenate across chunk boundaries; indexed wiretap event records regain their removed delimiters.
Fields accumulate until a blank line. Data fields join with newlines and remove only one optional leading space.
LF, CRLF, CR, comments, multiple events, and `[DONE]` are supported.
An unterminated final data event is incomplete evidence, not a completed turn.

Malformed reassembled events produce a safe capture error naming the file and JSON offset.
C4 isolates that error to one UNKNOWN session and continues checking the roster.
C1 returns Unknown selection. C10 preserves runner rows, records the affected native case as INCONCLUSIVE, and keeps checked failures dominant.
The unestablished C10 parsed predicates are null, not true.

## Checks

- Initial red: six tests, four parser errors. [Log](red.log).
- Initial green: six tests passed. [Log](green.log).
- Final restore red: seven tests, four parser errors and one unterminated-event failure. [Log](restore-red.log).
- Restored green: all seven tests passed, with exact fixed bytes restored. [Log](restore-green.log).
- Whole offline suite: 65 tests passed. [Log](suite.log).
- `git diff --check` passed.
- Deslop was not installed in either plugin directory. The implementation diff was reviewed manually for scope, comments, and unnecessary abstractions.

`restore_check.py` loads the three original parser files from `bbb32977`, runs red tests and saved-run grading, and restores the fixed bytes in a finally block.
`reevaluate.py` rejects socket connections and reuses the skill's grading functions. It checks the selector source file against the saved roster's SHA-256.
Neither script modifies a saved run or reserves POSTs.

Run the offline suite with `TMPDIR=<private tmp> python3 -B -m unittest discover -s tests -p 'test_*.py'` from the skill root.
Run `python3 -B tests/evidence/sse/restore_check.py` for the counterfactual.

## Offline saved-run results

[PR36 receipt](pr36-offline.json): C1 is NOT VERIFIED with Selector Inactive. All nine C10 runner rows remain PASS.
C10 is INCONCLUSIVE because Luna's native evidence is malformed. It cannot honestly be VERIFIED from these redteam copies.
C4-trace is INCONCLUSIVE and reports all nine sessions.

| Session | C4-trace |
| --- | --- |
| `k5s6-smoke-sol` | INCONCLUSIVE |
| `k5s6-smoke-opus` | VERIFIED |
| `k5s6-smoke-qwen` | VERIFIED |
| `k5s6-smoke-grok` | VERIFIED |
| `k5s6-smoke-opus-searchon` | VERIFIED |
| `k5s6-native-opus-2turn-v2` | VERIFIED |
| `k5s6-native-sol-2turn` | VERIFIED |
| `ts-native-luna-2turn` | UNKNOWN |
| `ts-native-terra61-2turn` | VERIFIED |

Sol's earlier unsuccessful primary streams remain incomplete evidence. Luna names `resp-006.jsonl` and JSON offset 490.
Terra's title corruption does not affect its primary trace.

[U3 receipt](u3-offline.json): VERIFIED for all nine sessions on
`/Users/palanisd/k5s6-verification-evidence/20261203T205216.434762Z-U3-d722f53e`.
The complete U3 receipt is identical to [the base parser's receipt](baseline-u3.json), not merely the same aggregate verdict.
Both re-evaluations forwarded zero POSTs.

## Remaining capture finding

The wiretap redaction bug is outside the authorized skill folder and remains unfixed.
The expected C10 VERIFIED verdict is not established on PR36's malformed copy.
No live check was run, and no provider behavior changed.
