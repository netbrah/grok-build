# Formal CI

Run the shared checks from the repository root. Choose a tier explicitly. Use a separate output directory for each concurrent invocation.

```bash
formal/ci/gate.sh --tier fast
formal/ci/gate.sh --tier deep
formal/ci/gate.sh --tier fast --only tlc
formal/ci/gate.sh --tier fast --only kani
formal/ci/gate.sh --tier fast --only anchors
```

| Tier | TLC configurations | Kani checks | Code anchors | Total |
|---|---:|---:|---:|---:|
| Fast | 81 | 22 | 26 | 129 |
| Deep | 81 | 23 | 26 | 130 |

The deep tier adds the `h1_n10` proof. Both tiers include all 14 Kani mutants and all 71 negative TLC configurations. The files in `receipts/` describe historical runs and have different totals.

The hosted search suite has its own runner at `formal/hosted-search/run-all.sh`. Session v2 runs separately through `formal/session-v2/run_tlc.sh` and `formal/session-v2/checker/run-conformance.sh`.

## What the gate checks

* Each TLC configuration in `manifest.tsv` must resolve with its model to exactly one suite. The model lives at `spec/<model>.tla` and the configuration path is relative to the same suite. A passing model must match its reviewed distinct state count. An expected violation requires a reported property violation.
* Each Kani row in `kani.tsv` names a proof harness and optionally a mutant. The runner stages a private copy of the sidecar and the live session kernel. It applies each mutant in that copy. Proofs must verify and mutants must produce assertion counterexamples. A surviving mutant, a patch failure, a timeout or a missing verdict fails the gate.
* Each row of `anchors.tsv` identifies a reviewed source span. The gate verifies the digest at that span in both the cited ancestor commit and the working tree. A skipped anchor also fails.
* The gate checks the requested worker tasks against the selected manifests and reconciles every individual result, including anchors. A missing, unexpected, malformed or duplicate result fails even when the total count matches.

The gate prints one row per check with the verdict, evidence and rerun command. It exits with status 0 on success, 1 on a failed check and 2 for invalid arguments or missing tools.

## Environment

Use Bash, Python 3, Git with full history, `timeout`, Java 11 or newer and Kani. See [the Kani sidecar](../kani/README.md) for the proof setup.

| Variable | Default | Purpose |
|---|---|---|
| `TLA2TOOLS` | `formal/tools/tla2tools.jar` when present | Absolute path to the TLC jar |
| `JAVA` | `java` | Java executable |
| `JOBS` | Half of available CPUs, at least one | Concurrent tasks, each TLC process has one worker |
| `TLC_HEAP` | `1500m` | Heap per TLC task |
| `TLC_TIMEOUT` | `1800` | Seconds per TLC task |
| `KANI_TIMEOUT` | `900` | Seconds per proof or mutant |
| `OUT` | New temporary directory | The task list, logs and result records |

## Updating the shared checks

Edit the reviewed TSV files directly. To add a TLC case, append a tab-separated row with the model, relative configuration, `P` or `V`, tier and distinct count. Use `-` for the count on a negative case. Pair each new property with a negative case. Review both results before accepting a changed count.

For a Kani row, record a unique ID, harness, mutant patch stem or `-`, `CEX` or `VERIFIED`, and tier. Patches live under `formal/kani/mutants/`.

For an anchor, record the model, repository-relative path, inclusive line range, SHA-256, reviewed commit and a note describing the correspondence. The digest covers nonempty stripped lines joined by LF. Use `python3 formal/ci/anchors.py check` to locate drift. Review the model against the implementation before editing any range. After committing the reviewed source, run `python3 formal/ci/anchors.py seed` for new rows with a placeholder digest of `-`, or `formal/ci/gate.sh --update-anchors` to repin reviewed changes. Verify the diff and rerun both tiers.
