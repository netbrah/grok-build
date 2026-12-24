# Session v2, DIN-73

Run the bounded safety checks from the repository root.

```sh
formal/session-v2/run_tlc.sh
python3 -m unittest discover -s formal/session-v2/checker -v
RUST_MIN_STACK=8388608 cargo test -p xai-grok-session-kernel --test conformance
```

The runner checks the [trace matrix](checker/README.md), then runs TLC breadth first with one worker, fingerprint polynomial 0 and deadlock detection enabled. It needs Python 3, Java and the campaign TLC jar. The runner resolves the jar with `${TLA2TOOLS_JAR:-${TLA2TOOLS:-$root/../tools/tla2tools.jar}}`, where `$root` is the suite directory. Set `JAVA` to select the executable. With the macOS system launcher, the script can use Homebrew OpenJDK. Use `--out /tmp/new-directory` to keep each TLC log and JSON counterexample. The default run uses temporary storage.

The Rust integration test sends observations from the live kernel to `checker/check_trace.py`. It also changes one observation in each trace and checks that the checker rejects it for the expected invariant.

## Bounds and assumptions

| Module | Finite state space |
| --- | --- |
| [JournalAtomicity](spec/JournalAtomicity.tla) | One admitted session, two hosts, three generations, three turns, two head moves, one unanswered call and up to two delayed frames per superseded generation. Host A wins the first lease by symmetry. |
| [CompactionV2](spec/CompactionV2.tla) | Six ordered entries with unordered IDs, zero or one prior summary, one compaction attempt, three candidate cuts, five cache states, three replay targets and one cancellation with up to five seconds of drain. |
| [BindingReplay](spec/BindingReplay.tla) | Nine canonical blocks, three rewrite positions, 18 target affinities, one request-local rejection and one retry. Switching remains possible before rejection and after the retry. |
| [ToolSchemaPairing](spec/ToolSchemaPairing.tla) | Two profiles, five wires, up to three completed pairs, two deferred tools in either order, one compacted context, sticky 422 demotion and an asynchronous exec or notify result. |

The journal assumes atomic exclusive creation and durable publication of the lease header. Local liveness uses the boot and process identity. Only explicit override or release permits a cross-host handover. Each generation starts near the 16 MiB limit so a real roll occurs within the bound. Frame checksums and BLAKE3 identities are symbolic. A reverse scan validates the predecessor links before the forward fold. TLC compares that fold with acknowledgements recorded separately from physical delivery.

Compaction models provider outcomes and cuts. The cold passes summarize older material, capture recent state, then merge. The replay model keeps canonical data constant and the tool model uses length and alphabet classes for wire IDs. The Python traces exercise concrete ID strings. These models check the specified transitions within their bounds. They assume filesystem primitives, codecs and providers behave as modeled and do not exercise a Rust implementation.
