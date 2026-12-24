# Session v2 conformance

Run from the repository root with Python 3 and the standard library.

```sh
formal/session-v2/checker/run-conformance.sh
python3 -m unittest discover -s formal/session-v2/checker -v
python3 formal/session-v2/checker/check_trace.py formal/session-v2/checker/traces/profile-roundtrip.json
```

The direct checker accepts one or more JSON files. It exits nonzero on any failing observation, including a negative fixture checked directly. Run the following command to see the standalone failure.

```sh
python3 formal/session-v2/checker/check_trace.py formal/session-v2/checker/traces/opaque-leak.json
```

## Expected verdicts

[verdicts.tsv](verdicts.tsv) lists every config in `../cfg/` and every fixture in `traces/`. Each row specifies a model, filename, expected verdict, target invariant and optional pinned state count. The matrix command checks inventory and runs all fixtures. Only `PASS` and `VIOLATION` are valid expectations. A negative fixture must end on the exact named violation. A malformed trace, missing row, duplicate, survivor or different violation fails the command.

[run_tlc.sh](../run_tlc.sh) also checks all configs. Each base must exit 0 with a complete search, an empty queue and the pinned distinct count. Each mutant changes one behavior in its base module via `Mutant` and enables the targeted base invariant. The gate requires TLC exit 12, the exact named invariant error and a connected JSON counterexample from that module. Every base invariant has a mutant. The runner reports distinct states and elapsed wall seconds per Java invocation, including startup. Mutant counts stop at the first counterexample.

## Observable traces

Each file has a `model` and a nonempty, ordered `events` array. The examples below give the exact fields. IDs, hashes, origins and account scopes are test labels.

### JournalAtomicity

A [reservation](traces/empty-intermediate-lease-gen.json) names a generation and writer UUID. The `lease` event reports publication of its durable header. A `crash` reports whether the old writer was fenced before takeover. Only a fenced reservation without a header can be skipped. A [published header without payload](traces/lease-only-predecessor.json) is a predecessor.

Only the first published header has a null `cut`. Each later cut records `prev_gen`, `prev_writer_uuid`, `accepted_through_seq`, `accepted_through_in_band_seq` and `accepted_tail_crc32c`. Both counters start at zero. Each frame, including a header, advances the sequence. Only in-band frames advance the derived driver counter. The current out-of-band tags are [`SignalDelivered` and `StepCancelRequested`](traces/non-driver-tags.json). Admissions and withdrawals need explicit tags when their callers exist.

The adapter supplies the stored `crc` and the `computed_crc` over the exact JSON bytes before decoding. The checker compares these observations. It never reserializes the body. A [read](traces/late-frame-sealed.json) lists the accepted `[gen, seq, crc]` triples in order. Excluded bytes past a sealed cut cannot invalidate the prefix.

A [turn](traces/two-calls-two-crashes.json) records its entry, parent, model, effort and call ordinals. Each `ToolResult` closes one pending `(entry, ordinal)` on the active ancestry. A recovered call requires an interrupted result. Pending calls block new turns, release and head moves. The [branch view](traces/active-branch.json) reports bindings, loads, overlays and results with their owning entries.

### CompactionV2

`append` and `pair` add fresh entry IDs. A pair appends an adjacent call and result. A [rewind](traces/compaction-rewind.json) keeps the specified ancestor and discards its suffix. ID zero denotes the root. A [publication attempt](traces/compaction-fenced.json) starts at `begin` and reports `published` at `compact`. Any head revision, rewrite or stop invalidates the attempt, even if the old head returns.

A [checkpoint](traces/compaction-independent-cursors.json) stores its source binding, canonical through-entry and independent provider cursor. `restore` supplies an [untrusted checkpoint](traces/compaction-restore.json). Each representation needs its own pair-closed cursor on the active ancestry. Try the newest native blob on exact affinity, then its canonical summary, then older readable records. Raw replay uses a null blob and cursor zero. A projection reports the blob, through-entry and complete ordered tail.

### BindingReplay

[Full affinity](traces/gemini-affinity.json) includes provider, wire, endpoint origin, model, account, pin, Responses framing, thinking mode and the set of replay-affecting betas. Compaction and Gemini signatures require equality across all nine fields for opaque reuse.

A [rejection](traces/retry-target.json) pins a block hash, attempt, head and target affinity. The `retry` event reports HTTP status and the complete persisted overlay set at headers. HTTP 200 opens a stream. Only a matching `response.completed` terminal adds the pending suppression. Failure, [EOF](traces/retry-eof.json) and cancellation preserve earlier successes. Each projection filters only the accepted hash and affinity pairs.

### ToolSchemaPairing

A [completion](traces/profile-roundtrip.json) identifies the call by entry and ordinal. Only explicitly composite Responses IDs split at `|`. Other [literal pipes](traces/literal-pipe.json) belong to the provider ID. A switch reports live tools and historical pairs in completion order. On each wire, aliases stay unique and stable even if a [later provider ID collides](traces/stable-alias-collision.json).

Both halves must match and satisfy the [wire limits](traces/wire-id-boundaries.json). Chat accepts 1 to 40 ASCII letters, digits, underscores or hyphens. Messages, GenerateContent and Interactions accept 1 to 64 characters from the same set. Responses uses nonempty IDs.
