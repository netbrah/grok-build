---
name: verify-messages-replay-order
description: Verify Anthropic Messages replay order and protected thinking bytes after changes to stream assembly, thinking replay, or D2 search lowering. Use for replay-order regressions and /verify-messages-replay-order.
---

# Verify Messages replay order

This is an offline, bounded check of the actual Rust code, not an unbounded proof or a live provider acceptance test. Run it before accepting changes to the covered stream or Messages encoder. Findings remain findings; do not edit product code or weaken an assertion to get a green result.

## Properties and harm

- **P1:** The ordered sequence of `thinking` and `redacted_thinking` blocks across the replayed transcript equals the provider's sequence, with text, signature, and redacted data byte-identical. Dropped or changed protected reasoning can reject a continuation with HTTP 400.
- **P2:** Thinking/redacted blocks keep their position relative to search calls/results and client tools under D2 lowering. A message split must not change the monotonic provider-to-replay mapping.
- **P3:** The full block sequence, text included, is unchanged except for D2's specified translation. Text aggregation or relocation is a fidelity bug; existing isolated F-B live probes returned 200, not a general guarantee.

The oracle translates `server_tool_use` to an ordinary assistant `tool_use` with the same id/name/input and `tool_search_tool_result` to a user `tool_result` containing the reference list. It neither copies the assembled IR nor implements a second stream assembler. Request cache-control annotations, the initial user prompt, client tool results, and the synthetic continuation sentinel are outside the response-block comparison. Protected field bytes and every selected response block are compared without normalization.

## Rerun

From `/Users/redacted.invalid/Projects/upstream/wt/grok-ship-native`, run:

```sh
python3 .grok/skills/verify-messages-replay-order/scripts/verify.py
```

The runner uses the repository's Rust 1.94.0 and proptest 1.10.0, the pinned SDK/build environment, release profile, and `/Users/redacted.invalid/hts-ship-native-target` only. Private receipts live outside the target under `/Users/redacted.invalid/Projects/upstream/grok/plans/items/ship-gemini-merge/.scratch/regex-search/replay-order-contract/` so target cleanup cannot delete them. It checks for sibling Cargo/rustc first and waits rather than signalling them. A disk guard terminates only its own Cargo process group below 8 GiB free. If it reports `FAILED disk-guard`, message `/root` immediately with the receipt path; do not clean or move another lane's files.

Ordinary non-ignored tests guard the currently working signed-thinking/serial-search domain. The runner then explicitly executes the ignored, expected-failing full properties and bounded census. A successful runner exits zero with **GUARDS_PASS_WITH_FINDINGS**, not “the full contract passed.” Each expected failing Cargo invocation must contain a real property counterexample and a failed test; a compilation, parser, or setup error is not a finding receipt.

## Coverage and sync

**Original source sync (historical):** `e5a5ce0fe30a8a8a5f7c6dfe3b546e7ef2f6dbdd` (`feat/catalogue-flip`). Current checks are recorded below. Move a source pin only after re-reading the covered code, confirming the oracle and generator still describe it, and rerunning the checks and relevant mutation exercise.

| File (relative to repo root) | Covered functions or boundary |
| --- | --- |
| `crates/codegen/xai-grok-sampler/src/client.rs` | `parse_messages_stream_event`: real JSON/SSE event decoding |
| `crates/codegen/xai-grok-sampler/src/messages_continuation.rs` | `MessagesStreamFrame::decoded`: the production parsed frame; native checkpoint sealing is not exercised |
| `crates/codegen/xai-grok-sampler/src/stream/messages.rs` | `stream_messages_tracked`: content start/delta/stop assembly and completed ordinary items |
| `crates/codegen/xai-grok-sampling-types/src/conversation.rs` | Ordinary `ConversationItem` serde round-trip; not the chat-state disk transaction |
| `crates/codegen/xai-grok-sampling-types/src/conversation/messages.rs` | `build_messages_request`, D2 discovery lowering, orphan cleanup, result hoisting, `strip_thinking_blocks`, and trailing-assistant repair |
| `crates/codegen/xai-grok-sampling-types/src/request_validation.rs` | `validate_and_encode_messages_request`: real invariant validation and wire serialization |
| `crates/codegen/xai-grok-shell/src/session/acp_session_impl/switch_projection.rs` | `PRODUCTION_NATIVE_HISTORY_MODE` / `select_native_history`: inspected Inactive routing assumption; the shell actor is not invoked |
| `crates/codegen/xai-grok-sampler/src/stream/messages_replay_order_contract_tests.rs` | Generator, independent oracle, P1/P2/P3 assertions, and finite exhaustive checks |

## Bounds and assumptions

- Each generated property is configured for up to 256 accepted cases, ChaCha seed `[47; 32]`, and at most 4096 shrink steps. An expected-failing property stops at its first counterexample and shrinks it. Prefix length is 0–12 blocks; a final `tool_use` is appended only when no client tool is present, so the response has at most 13 blocks and always has a continuation obligation.
- Seven generator kinds cover the six requested kinds plus regular thinking with an empty readable field and a nonempty signature (`display: omitted`). IDs are unique. Search results follow their matching calls; multiple outstanding searches are allowed in the full domain and paired FIFO. No result-before-call or unanswered-search shape is claimed provider-valid.
- Payloads contain 0–16 characters from `a`, newline, NUL, quote, backslash, accented and combining Unicode, and an astral character. Thinking and redacted values carry nonempty per-block prefixes; omitted thinking alone has empty text. Signatures are opaque synthetic strings, not cryptographically valid provider signatures.
- Both authoritative-start and delta-fed forms run. Text/thinking/JSON input use two fragments; one full signature delta completes thinking. Network/SSE byte chunks are 1–32 bytes and may split UTF-8. Thinking deltas carry the documented `estimated_tokens: null` shape. Actual TCP, deadlines, cancellation, and malformed streams are outside this input contract.
- The passing finite guards enumerate complete serial-search/captured-domain prefixes through length 6, in both feed forms (at most 7 response blocks). Client calls are after reasoning/search anchors; text is ignored only by P1/P2, never by P3. P3's passing control additionally permits at most one text block after all reasoning/search and before client tools.
- The expected-failing full census enumerates all complete prefixes through length 4 over all seven kinds, in both feed forms (at most 5 response blocks). It evaluates every case before reporting counts and shortest witnesses. This is exhaustive over these shapes and fixed witness payloads, not every possible payload byte string.
- The request stays on Inactive, the same model owns reasoning and replay, default older-thinking replay is on, and sizes are below the older replay cap. Generated searches alternate regex `pattern` and BM25 `query`, starting with regex, with one declared, nonempty `probe` reference. The shape alphabet, seed and single-regex controls are unchanged. Requests containing BM25 declare both variants. The captured regex fixture also checks fragmented input assembly, discovery/display pairing, persistence and exact D2 lowering. Empty/error results, callers, citations, other hosted tools, cross-model projection, compaction, legacy persisted repair, and Selected native history need separate coverage.

## Real bug versus modelling error

1. Read the minimal provider sequence and the replay sequence. Check the generated start/delta/stop events reconstruct that provider sequence and contain the required client results and declared references.
2. A parser/stream failure, compiler error, rejected generated request, or changed production routing assumption is a setup/coverage problem until attributed; it is not an invariant counterexample. The runner refuses to treat it as one.
3. Check only the specified D2 translation in `build_messages_request`. A known translation such as omitted `is_error: false` is an oracle correction, not a product bug. Do not normalize or reorder thinking, signatures, redacted data, or text to make an assertion pass.
4. A completed stream and successfully encoded request with a different protected or full block sequence is a real code-level finding for this input domain. It is not automatically a live-provider 400: cryptographic acceptance, provider reachability, and deployment behavior are not tested here.
5. If behavior is intentionally changed, preserve the old failing witness, document the new contract, revise the oracle only to reflect that contract, and move the sync pin after verification. Use `/maintain-formal-verification-skill` for this maintenance.

## Able to fail

The same runner accepts `--prove` to temporarily reintroduce the real pre-fix two-accumulator hoist, run P2/P3 controls, then corrupt a real thinking signature and run P1/P3 controls. It banks the original file in the receipt directory, restores in `finally`, refuses to overwrite a concurrent edit, checks bytes and SHA-256, and reruns the complete default check after restoration. Do not commit or leave the scratch mutation in place.

P1 alone cannot detect the hoist: that transformation preserves the thinking-only subsequence by definition. The exercise records P1 passing on that mutant rather than quietly folding relative-order P2 into P1. The separate signature mutant supplies P1's independent able-to-fail proof.

## Original verified results and findings

At the source sync above, the four ordinary guards pass: three generated properties with 256 accepted cases each, and 2186 exhaustive captured-domain feed/shape cases. Seven explicitly run ignored targets fail behaviorally. The full census runs 1898 cases and reports P1/P2/P3 mismatch counts of 1524/1656/1806. These counts are not estimated production failure rates.

Let `T(t,s)` mean thinking text/signature, `R(d)` redacted data, `X(x)` text, `C` a client `tool_use`, and `Sᵢ/Aᵢ` a matched server-search call/result. All witnesses include the required next-request client result and declared reference.

| Finding | Shortest provider witness | Replay under D2 |
| --- | --- | --- |
| **F-A** | `R(d), C` | `C` — redacted thinking is never added to the ordinary items |
| **F-B** | `C, X(x)` | `X(x), C` — text is relocated into the aggregate; `X(x), T(t,s), C → T(t,s), X(x), C` is the protected-boundary variant |
| **F-C** | `C, T(t,s)` | `T(t,s), C` — client calls accumulate in the trailing Assistant |
| **F-D** | `T("",s), C` | `C` — the encoder drops signed omitted thinking |
| **F-E** | `S₀, S₁, A₀, A₁, C` | `D2(S₀), D2(A₀), X(summary), C` — the second call is removed and the second answer degrades to text |

F-A/F-B are the named inherited fidelity gaps. F-C/F-D/F-E are additional code-level findings, not fixes. F-C and F-E have no observed live provider response establishing their reachability. F-D's empty readable field is documented. No new HTTP 400 is claimed. The existing isolated F-B live probes returned 200 in 3/3 cases; that is neither permission to reorder nor a universal no-400 result.

The mutation exercise passed at `20261130T034420Z-96226`: hoist P2/P3 fail, hoist P1 passes, and signature corruption P1/P3 fail. Both source restorations match SHA-256 `9b30765fe9e7158fab780ffea41615bec707281837bd13bf741d3579ee75b78a`, independently equal to HEAD. Restored guards pass and the explicit findings return to their recorded failures. The exercise took 320.17 seconds including sibling-build waits and recompilation; normal rerun timings are recorded in the progress log.

Evidence and progress: `/Users/redacted.invalid/Projects/upstream/grok/plans/items/ship-gemini-merge/REPLAY-ORDER-CONTRACT-r1.md`. New per-command logs, hashes, timings, restoration snapshots, and `summary.json` live under `/Users/redacted.invalid/Projects/upstream/grok/plans/items/ship-gemini-merge/.scratch/regex-search/replay-order-contract/`. The original target-local receipts may have been removed by target cleanup. Treat a fresh result as authoritative only after reading its summary and confirming the product file has no scratch diff. No full campaign GATE or new live call is part of this test-only check.

## Current regex extension

On `feat/anthropic-regex-search`, based on `747d631e2f20deb69b2e8bd16de7c85ac8ab003f`, the 2026-11-30 rerun passed seven ordinary guards, including the captured regex assembly/D2 regression and the mixed-variant parallel-pair guard. All seven ignored targets still fail behaviorally. The unchanged 1898-case census reports `[1524, 1654, 1804]`; the same nine F-A/F-B/F-C/F-D property/finding classes remain. F-E was fixed at the base and remains absent. The oracle and production Inactive selector were not changed.

All four single-search encoded control hashes and lengths match the saved pre-extension controls exactly. The added declaration regression also kills a drop-regex mutant; restoring `conversation/messages.rs` is byte-identical at SHA-256 `b70ee0d41a0de5d688627b4bfd1f2698a89affc9dcd839a603a26f2bed164967`, followed by 1010 passing sampling-types tests. This is not a claim that full P1/P2/P3 or live provider behavior is green.

Current receipts: `/Users/redacted.invalid/Projects/upstream/grok/plans/items/ship-gemini-merge/.scratch/regex-search/replay-order-contract/20261130T131223Z-487/summary.json` and `/Users/redacted.invalid/Projects/upstream/grok/plans/items/ship-gemini-merge/.scratch/regex-search/contract-comparison.json`. Progress and the separate live acceptance results belong to `/Users/redacted.invalid/Projects/upstream/grok/plans/items/ship-gemini-merge/REGEX-SEARCH-r1.md`.
