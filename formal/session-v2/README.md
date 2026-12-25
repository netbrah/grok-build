# Session v2, DIN-73

Run the bounded safety checks from the repository root.

```sh
formal/session-v2/run_tlc.sh
python3 -m unittest discover -s formal/session-v2/checker -v
RUST_MIN_STACK=8388608 cargo test -p xai-grok-session-kernel --test conformance
```

The runner checks the [trace matrix](checker/README.md), then runs TLC breadth first with one worker, fingerprint polynomial 0 and deadlock detection enabled. It needs Python 3, Java and a TLC jar. Set `TLA2TOOLS_JAR` or `TLA2TOOLS` (default `formal/tools/tla2tools.jar`) and optionally `JAVA` to select the executable. With the macOS system launcher, the script can use Homebrew OpenJDK. Use `--out /tmp/new-directory` to keep each TLC log and JSON counterexample. The default run uses temporary storage.

The Rust integration test sends observations from the live kernel to `checker/check_trace.py`. It also changes one observation in each trace and checks that the checker rejects it for the expected invariant.

## Bounds and assumptions

| Module | Finite state space |
| --- | --- |
| [JournalAtomicity](spec/JournalAtomicity.tla) | One session and up to three reservations. The handover workload explores two hosts, a turn, a signal or cancel request, and up to two late frames per superseded generation. Local recovery explores three turns, two head moves and two pending calls across two crashes. |
| [CompactionV2](spec/CompactionV2.tla) | Six initial entries with unordered IDs, one tool pair, one fresh append, three rewind depths and 12 replay affinities. One attempt has three candidate cuts, four native cursors, five cache states and up to five seconds of cancellation grace. |
| [BindingReplay](spec/BindingReplay.tla) | Ten canonical blocks, three rewrite positions, 20 target affinities, two symbolic heads with shared history and up to three serial retry attempts. |
| [ToolSchemaPairing](spec/ToolSchemaPairing.tla) | Two profiles, five wires and three ID histories of up to three completed calls. Two deferred tools can load in either order. The model includes compaction, sticky 422 demotion and asynchronous exec or notify results. |

## What the checks cover

Both journal workloads use the same reverse scan. Exclusive creation reserves a lease. Only a durable `LeaseAcquired` publishes a generation. A fenced, unpublished reservation leaves a gap. A lease-only generation contributes a frame. The reader validates the five fields of each `SegmentCutRef` before folding accepted prefixes. TLC compares the fold with independently recorded acknowledgements.

Host A wins the first reservation by symmetry. A local probe compares boot and process identity. A remote handover requires release or explicit override. Each generation starts near the 16 MiB limit to exercise segment rotation. The model abstracts an incomplete header as an empty slot and checks whether later completion invalidates a skipped link. CRC32C and blob identities are symbolic.

Compaction can publish a checkpoint only while the head revision, rewrite watermark and stop generation still match the attempt. Replay checks each representation against the active entry IDs. Binding replay separates HTTP headers from terminal events. Pairing models ID lengths, character classes and collisions. The [conformance fixtures](checker/README.md) exercise concrete strings and ordered observations.

These are bounded safety checks. They assume the modeled filesystem operations, codecs and provider events. They do not exercise the Rust implementation or live providers.
