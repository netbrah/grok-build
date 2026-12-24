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

Each file contains a `model` and a nonempty ordered `events` array. These fixtures describe observable behavior independently of TLC's internal state representation. Use the linked examples for exact fields. Names and hashes are opaque test labels.

| Model and example | What the checker compares |
| --- | --- |
| [JournalAtomicity](traces/late-frame-sealed.json) | Each lease seals the last acknowledged generation, sequence and CRC. Old physical appends may still arrive. A read must return exactly the acknowledged triples in order. |
| [CompactionV2](traces/summary-fallback.json) | Each projection must use the newest readable blob and its matching cursor. The fixture convention makes native blobs Codex-only. With no readable checkpoint the expected pair is `null` and 0. |
| [BindingReplay](traces/retry-target.json) | A reject names a block hash and target affinity. The retry reports HTTP status and the entire persisted overlay set. Only 200 adds a pair. Projections preserve the order of all unaffected blocks. |
| [ToolSchemaPairing](traces/profile-roundtrip.json) | A completion matches composite IDs on the call half. Each switch reports live tools and ordered historical pairs. IDs must be stable on each wire, unique and paired. Messages IDs must match `[A-Za-z0-9_-]{1,64}`. |
