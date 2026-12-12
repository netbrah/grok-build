# formal/ci: the formal gate

One entrypoint for every formal check under `formal/`:

```sh
formal/ci/gate.sh --tier fast      # PR gate, about 2 min on 8 cores (JOBS=4)
formal/ci/gate.sh --tier deep      # nightly: fast + large configs + h1_n10, about 5 min on 8 cores
formal/ci/gate.sh --tier fast --only tlc|kani|anchors
formal/ci/gate.sh --update-anchors # after a human re-review of a drifted model only
```
Exit 0 when every check passes, 1 when any check fails, 2 on usage error or a missing tool. Output is one table row per check (check, verdict, detail, command) plus a summary line. Detail holds TLC `P|V generated/distinct/depth` or kani `VERIFIED|CEX <time>`. Each row's command reruns that one check by hand.

## checks
| check | source | passes when |
|---|---|---|
| kani harnesses | `kani.tsv` rows with mutant `-` | `cargo kani --harness H` in `formal/kani` reports VERIFIED |
| TLC configs | `manifest.tsv` | TLC verdict equals `expect` (P = no error, V = invariant or temporal property violated). P rows also need the manifest's `distinct` count to match exactly, so a model edit shows as "model drift" |
| mutant kill | `kani.tsv` rows with a mutant, and `manifest.tsv` V rows | each mutant gives a counterexample. A surviving mutant or negative config fails as `vacuous gate` |
| residual pins | `check-residual.py` | `LRS_res_*` manifest rows must expect V and carry column 6 `residual pin`; no other row may carry it. `gen-manifest.py` emits the label from the name |
| anchor drift | `anchors.tsv` | the cited lines in the checked-out tree still hash to the stored sha256. Otherwise it fails with `moved to A-B; re-review model X` or `text changed; re-review model X` |

Tiers: `fast` runs the rows marked `fast`; `deep` runs every row. Anchors run in both tiers.

## environment
| var | default | |
|---|---|---|
| `TLA2TOOLS` | `formal/tools/tla2tools.jar` if present (it is not committed) | TLC2 2026.11.19 rev bc1b506, sha256 `fdffef247f563ef6edbfd44958d2a82db79e7564e07cb673262d896353fa6713`. The receipts were produced with this jar |
| `JAVA` | `java` | Java 11+. Receipts came from OpenJDK 21 |
| `JOBS` | nproc/2 | parallel tasks. Every TLC run uses `-workers 1`, so P counts are exact |
| `TLC_HEAP` | `1500m` | `-Xmx` per TLC run |
| `TLC_TIMEOUT`, `KANI_TIMEOUT` | 1800, 900 s | per task |
| `OUT` | temp dir | per-task logs in `$OUT/logs`. Logs are not committed |

kani: `cargo install --locked kani-verifier@0.68.0 && cargo kani setup` (CBMC 6.11.0, nightly-2026-08-21). The sidecar is described in `formal/kani/README.md`.

## measured (receipts/)
Measured 2026-12-10 on an 8 vCPU / 16 GB linux box, TLC2 2026.12.06 rev ee917f6 (tla2tools v1.8.0, sha256 28db9aef...), on a tree of grok-build 5585a8599 (kp-u4 merge) with this branch's `formal/` copied in, so all 32 anchors are in scope.
- `receipts/fast.txt`: 161 checks (12 kani, 117 tlc, 32 anchors), 0 failed, 0 anchors N/A, mutants killed 54/54, 177 s, JOBS=6. Run on a local scratch merge of kp-u5 25dadd8e6 into feat/native-playback 2ff670c45 (same tree as GitHub's refs/pull/68/merge 8e8035196) with this branch's `formal/` copied in.
- `receipts/deep.txt`: 494 checks (13 kani, 449 tlc, 32 anchors), 0 failed, 0 anchors N/A, mutants killed 212/212, 353 s, JOBS=4.

The longest fast-tier tasks are the kani K6 mutant (about 66 s) and h2 (about 49 s). TLC configs take 0.5 to 7 s each.

## anchors and scope
`anchors.tsv` columns: model, path, lines `A-B`, sha256, cited_at, note. The hash is taken over the cited lines after stripping each line and dropping empty lines.
- A row applies only when `cited_at` is an ancestor of HEAD. Rows cited on another line of history print `N/A`. Rows are cited at 5585a8599 (kp-u4 merge on feat/native-playback); after the kp-u5 review the 10 rows that n11 shifted (+12 lines in turn.rs, +4 in switch_projection.rs, same text) are cited at 25dadd8e6 (kp-u5 head, grok-build#68). 25dadd8e6 is an ancestor of the merge result only if #68 lands as a merge commit; a squash or rebase merge leaves those 10 rows N/A on feat/native-playback. This branch's own product tree is 5b1fcd2d, which is not on that line, so here every anchor prints N/A; run the gate on a feat/native-playback checkout at or after 5585a8599 with `formal/` from this branch to check them.
- If `cited_at` is missing from the clone, the row fails, because a shallow clone cannot decide scope. CI needs `fetch-depth: 0`.
- `--update-anchors` re-anchors in-scope rows to the current tree (new line range or new hash, `cited_at` set to HEAD). Run it only after someone has re-read the model against the new code, and say so in the commit message.
- `vacuity-sweep.py` lists each gated invariant (P row) that has no gated negative (V row for the same invariant in the same model family): `ADD` when a V receipt exists, `GAP` when none does.
- `anchors.py seed` fills rows whose sha256 is `-` from `git show cited_at:path`.

## adding to the manifest
- **A TLC config.** Add `model<TAB>cfg<TAB>P|V<TAB>fast|deep<TAB>distinct` to `manifest.tsv`. `cfg` is relative to `formal/native-playback/`. `distinct` is the receipt's distinct count for P rows, `-` for V rows. Keep fast rows under about 20k distinct states. Every new invariant needs at least one V row (a mutant or negative config) that kills it.
- **Notes.** `manifest-notes.tsv` (`cfg prefix<TAB>note`) records why a gating row is a code shape or a mutant, with its code lines and premise. It is documentation only; no gate reads it.
- **Regenerating from receipts.** `./gen-manifest.py > manifest.tsv` proposes rows from `formal/native-playback/logs/**/*.tsv`: per model up to 2 P and 1 V fast rows (distinct at most 20000), and up to 8 P and 6 V deep rows (distinct at most 400000). It keeps a row only when every receipt agrees on its verdict and its P count. It skips names listed in `manifest-exclude.tsv` (name, reason).
- **A kani kernel.** Put the kernel copy under `formal/kani/kernel/`, the harnesses in the sidecar, and `mutants/Kn.patch` (at least 5). Then add `kani.tsv` rows `id  harness  mutant|-  VERIFIED|CEX  tier`. Each mutant row names its cheapest killing harness.
- **An anchor.** Add a row with sha256 `-`, then run `python3 formal/ci/anchors.py seed`.

## coverage today
- 44 models have rows. TraceEvalR15 has none, because it is the conformance checker's trace module and is driven by `native-playback/checker/run-conformance.sh`, which is not wired in yet.
- No fast P row (P only in deep, since the smallest P config is over 20k distinct states): BlobReopenImpl, BudgetJoint, FormLatchNoGate, FormLatchRelease, LeaseRevoke, SplitBoot, SplitImpl, SplitIndet.
- No V row at all: OwnerHelper (its receipts are all P). It needs a mutant config.
- Not covered: the pack-local models under `native-playback/pr117/` (SideArm7bFC and others), which have their own runner.

## CI snippet (example only; this branch adds no workflow file)
```yaml
  formal-gate:
    runs-on: ubuntu-latest
    timeout-minutes: 20
    steps:
      - uses: actions/checkout@v4
        with: { fetch-depth: 0 }          # anchors need history
      - uses: actions/setup-java@v4
        with: { distribution: temurin, java-version: '21' }
      - name: tla2tools
        run: |
          curl -fsSL "$TLA2TOOLS_URL" -o "$RUNNER_TEMP/tla2tools.jar"
          echo "fdffef247f563ef6edbfd44958d2a82db79e7564e07cb673262d896353fa6713  $RUNNER_TEMP/tla2tools.jar" | sha256sum -c -
          echo "TLA2TOOLS=$RUNNER_TEMP/tla2tools.jar" >> "$GITHUB_ENV"
        env: { TLA2TOOLS_URL: '${{ vars.TLA2TOOLS_URL }}' }   # host the pinned jar
      - name: kani
        run: cargo install --locked kani-verifier@0.68.0 && cargo kani setup
      - name: gate
        run: JOBS=4 formal/ci/gate.sh --tier fast
```
For the nightly deep tier use the same job with `--tier deep` (schedule trigger). On the Mac use `JOBS=12 JAVA=/opt/homebrew/opt/openjdk/bin/java`.
