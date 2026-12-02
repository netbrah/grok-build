# Native continuation

A user searches for an available tool, executes it, and uses the same tool on a later turn. Selected playback must preserve native history rather than replay a converted search pair.

## Sub-features

- C1 is built. It observes the second-turn Messages replay and durable native files on the intended Opus row.
- C10 is built. It checks the existing search continuation controls.
- C2 and C5 are not built. They must check all protected bytes, signed-thinking interleave, parallel searches, accounting, and full Selected lifecycle continuity.

## How to get to it (user point of view)

Start Grok on `claude-opus-5.5`. Ask it to find the cluster probe tool and run `version` on the inert `vsim` fixture. On the next turn, ask it to reuse that tool for `help` without another search.

## Driving it with the runner

Preconditions: the installed binary and source stamp match, the profile has the Opus Messages row, the proxy key and CA are available, and the shared unit budget has room.

- Run `python3 -B "$SKILL/scripts/verify.py" --source-commit 6cbd7e04 --budget-id U1 --label baseline`. The existing `K5S6-NATIVE-OPUS-2TURN-V2` case drives both turns with real ACP.
- Read `checks/C1.json` and its request and native snapshot paths. Only an unconverted native pair with matching durable evidence establishes the U1 Selected observation.
- Read `checks/C10.json`. A compatibility pass is separate from C1 selection.
- `--checks C2,C5` reports INCONCLUSIVE without live calls. Those journeys are not implemented.

## Gotchas

- Today's installed `6cbd7e04` binary is expected to be Inactive. The skill must report NOT VERIFIED, not suppress the result.
- Passive native files and a provider's `server_tool_use` response do not prove selection.
- If the provider never emits the required search pair, C1 is INCONCLUSIVE.
- C1's pair observation does not prove whole-history fidelity, hidden write ordering, cancellation, or accounting.
