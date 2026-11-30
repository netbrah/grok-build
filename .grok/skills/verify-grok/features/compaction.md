# Compaction: local fallback and remote-v2

A user compacts an existing tool-using Sol conversation, then continues with a fresh tool lookup without losing the supported native search/deferral surface.

## Sub-features

- `compact-local`: an 8192 output cap selects local full-replace summarization, not an invalid remote trigger.
- `compact-remote`: a supported existing cap permits a real remote-v2 trigger and provider compaction output.
- `compact-continue`: the next primary keeps native client search, read-file deferral and `store:false`, then executes the new probe.

## How to get to it (user POV)

In a Sol session run `/compact` after discovering/calling refprobe with `version`; then ask for `help`. ACP `session/prompt` carries the same slash command and follow-up.

## Driving it with verify-grok

Preconditions: fresh Sol/refprobe run and doctor PASS. Pick one engine; do not try both with one profile.

- **Local.** Set a unique `NAME`/`RUN`; run `python3 -B "$VERIFY" init --name "$NAME" --fixture refprobe --profile compaction-local`, doctor, then `python3 -B "$VERIFY" acp --run "$RUN" --journey compaction-local --max-posts 12`.
- **Remote.** In another run initialize with `--profile compaction-remote`, doctor, then `python3 -B "$VERIFY" acp --run "$RUN" --journey compaction-remote --max-posts 12`. The helper retains the original Sol cap and refuses a cap below 20000 instead of widening it.
- **Prove.** Run `python3 -B "$VERIFY" evidence --run "$RUN"`. Require a nonempty successful local compaction artifact and no trigger at 8192, or an input `compaction_trigger` plus actual provider `compaction` output for remote-v2. Both compact and next-primary bodies retain search/deferral, the cap and `store:false`; actual refprobe calls are `version` then `help`. Cleanup retains summaries and captures.

## Gotchas

- Remote-v2 is a normal streaming POST `/v1/responses` with a **trailing input item**, not a `/responses/compact` endpoint or top-level trigger field.
- Deferral here is the supported `deferred_tools = "read_file"` control, not a claim that all MCP schemas ride top-level on Responses.
- These exact user sequences ran in `.scratch/native-search/live-160f4a26/probe_binary.py`, with local P5-r3 and remote P5b receipts described in `NATIVE-SEARCH-FIX-r1.md`. Their helper rerun is not implied by the new Gemini cold proof.
