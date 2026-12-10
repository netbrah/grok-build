# kani sidecar: ruling A recount kernel (num_messages)

Branch `formal/kani-recount`, base `78146120c` (kp-wedge GREEN, ruling A). Everything here is under `formal/kani/`; nothing under `crates/` is changed. The extraction that would move the kernel into `crates/` is `extraction.patch`, **not applied**.

## layout
- `kernel/wake_count.rs`: the pure kernel, a copy of the extracted file (no I/O, serde, clock, async).
- `src/lib.rs`: sidecar crate `wake-count-kani`, includes the kernel by `#[path = "../kernel/wake_count.rs"]`. Holds harnesses h1-h4 and an exhaustive differential test.
- `Cargo.toml`: sidecar manifest. `[workspace]` keeps it out of the root workspace.
- `extraction.patch`: adds `crates/codegen/xai-grok-shell/src/session/storage/wake_count.rs` and rewires `summary_write.rs` / `mod.rs` (+8/-8, +1). Apply with `git apply formal/kani/extraction.patch` from the repo root. The kernel in the patch is byte-identical to `kernel/wake_count.rs`.
- `mutants/K1..K7.patch`: kernel mutants, each against `kernel/wake_count.rs`.
- `run-mutants.sh`: applies each mutant to a scratch copy (`git archive`), runs every harness, prints a tsv.
- `receipts/summary.tsv`: one row per (variant, harness) with verdict, kani time, unwind bound.

Recount site at GREEN: `crates/codegen/xai-grok-shell/src/session/storage/summary_write.rs:433-436,456@78146120c`. RED shape: `summary_write.rs:445@3fc11ae59` (`current.num_messages = before.num_messages;`).

## versions
- kani-verifier 0.68.0 (CBMC 6.11.0), kani nightly 2026-08-21 (rustc 1.100.0-nightly). Install: `cargo install --locked kani-verifier && cargo kani setup`.
- repo toolchain (cargo check/test of the extraction): 1.94.0.
- runner: 8 vCPU / 16 GB linux box, shared; wall times vary (h1_n6 measured 9 s and 26 s on the same code).

## commands (from `formal/kani/`)
```
cargo test                                   # exhaustive differential test, 597871 strings
cargo kani --harness h1_n6
cargo kani --harness h1_n10
cargo kani --harness h2_recount_equals_records_for_any_prior_and_interleaving
cargo kani --harness h2b_recount_after_a_consistent_prior
cargo kani --harness h3_unreadable_log_keeps_prior
cargo kani --harness h4_total_on_any_utf8
./run-mutants.sh                             # all of K1..K7 (use BASE=<sha> if HEAD lacks formal/kani)
./run-mutants.sh K6                          # one mutant
```
Runs were capped with `ulimit -v 6500000` and `timeout 300` (the box has 16 GB; the original `lines()/trim()` form ran CBMC out of memory).

## harnesses and bounds
The oracle is an independent byte-level segment scan (each `\n`-delimited segment counts if it holds a non-whitespace byte). It does not share the kernel's state machine.

| harness | property | bound | unwind |
|---|---|---|---|
| h1_n6 | any ASCII text: `count_nonempty_lines == oracle` | 6 bytes | 10 |
| h1_n10 | same | 10 bytes | 14 |
| h2 | wake abort: `recount_num_messages(Some(log), before) == records`; `before` any usize; log = p prior records + wake record appended or not (ul in {P, W}); blank lines, LF/CRLF, trailing newline optional | p <= 3, 2-byte records | 40 |
| h2b | same with `before == p` (summary in step before the wake); the only disagreement left is the wake's own record: the 3-vs-4 of 3fc11ae59 | p <= 3 | 40 |
| h3 | unreadable log (`None`) keeps `before` (documented fallback; near-trivial) | - | default |
| h4 | any valid UTF-8: no panic, count <= number of `\n` + 1 | 4 bytes | 6 |

`kani::cover!` points in h1 and h2 are all SATISFIED at GREEN. Cover results after a failure are not reliable.

## results
kani "Verification Time" in seconds. Verdict from `VERIFICATION:- ...`. GREEN = `78146120c`; RED = kernel transcribed from `3fc11ae59` (that source has no helper; `mutants/K1.patch` is the RED shape).

| variant | h1_n6 | h1_n10 | h2 | h2b | h3 | h4 |
|---|---|---|---|---|---|---|
| GREEN | PASS 26 | PASS 232 | PASS 45 | PASS 29 | PASS 0.04 | PASS 4.2 |
| RED (K1 shape) | PASS 29 | PASS 239 | FAIL 2.0 | FAIL 2.1 | PASS 0.01 | PASS 4.3 |
| K1 recount ignores log | PASS | - | FAIL 2.0 | FAIL 2.0 | PASS | PASS |
| K2 unreadable -> 0 | PASS | - | PASS | PASS | FAIL 0.05 | PASS |
| K3 whitespace-only line counted | FAIL 29 | - | FAIL 32 | FAIL 37 | PASS | PASS |
| K4 final record dropped | FAIL 34 | - | FAIL 42 | FAIL 40 | PASS | PASS |
| K5 count + 1 | FAIL 28 | - | FAIL 36 | FAIL 33 | PASS | PASS |
| K6 count.max(before) | PASS | - | FAIL 70 | PASS | PASS | PASS |
| K7 lone CR splits record | FAIL 38 | - | PASS | PASS | PASS | FAIL 4.9 |

7 of 7 kernel mutants killed. K6 (cached value leaks in) is killed only by h2, the any-`before` harness; K7 only by h1_n6/h4. RED h2b counterexample: p=3, wake record appended, before=3, so summary 3 and log 4.

K1-K7 are kernel-level mutants. They are not entries of `scripts/mutants/kp_wedge_mutants.py`: its M67 and M68 mutate `restore_wake_fields`, outside the kernel, so kani cannot see them. K1 is the kernel-level analogue of M67. Whether the cargo tests kill K6 or K7 was not checked.

## limits
- The original `text.lines().filter(|l| !l.trim().is_empty()).count()` did not finish under CBMC (out of memory at 2 symbolic bytes, timeout at 3). `lines()` goes through `memchr`, `trim()` through reverse char decode. The kernel is a one-pass `chars()` loop with the same result; the exhaustive differential test (`cargo test`) checks that on a 9-char alphabet (ascii, tab, CR, LF, NBSP, EM SPACE, U+0085, U+00E9) up to length 6.
- Non-ASCII whitespace semantics are covered by that differential test and the h4 no-panic bound, not by a kani equivalence.
- Not reachable: fs reads, the sidecar `flock`, serde, `Utc::now`, tokio/async, and whether `restore_wake_fields` calls the recount under the lock. The cargo tests and repo mutants cover that glue. The TLA+ model SpawnWakeN (CountAgree) covers the abort phases and interleavings, with the count abstracted to P/W.
- `cargo kani -p xai-grok-shell` fails: dependency `backtrace 0.3.76` does not compile under kani's pinned nightly (`E0659: unreachable is ambiguous`). Hence the sidecar-by-path layout.
