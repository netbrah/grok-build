# Model switch

A user selects another model without replacing the conversation, and the new row answers using actual prior user history.

## Sub-features

- `switch-accepted`: successful real ACP switch verdict.
- `switch-used`: a primary request uses the new row and recalls the marker.
- `switch-native-code`: code-bearing native switch strips foreign fields, covered by the proxy Gemini journey.

## How to get to it (user POV)

Use `session/set_model` in ACP, or `-c -m NEW_MODEL` in the same private cwd/home. Models come from `$SWITCH_FROM_MODEL` and `$SWITCH_TO_MODEL`, not a machine-specific literal.

## Driving it with verify-grok

Preconditions: both profile rows reachable, a completed baseline for the lighter variant, doctor PASS and owned state not yet cleaned.

- **Proxy full journey.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey model-switch --model "$SWITCH_FROM_MODEL" --to-model "$SWITCH_TO_MODEL" --max-posts 6`, then `evidence --check model-switch`. Require successful RPC, two actual rows, complete 200 streams and recalled `VERIFY_GROK_SWITCH_218`.
- **First-party lighter variant — UNVERIFIED.** From an already completed cheap baseline that returned `VERIFY_GROK_HEADLESS_218`, run `python3 -B "$VERIFY" headless --run "$RUN" --label switch-light --model "$ANTHROPIC_MODEL" --continue --max-turns 1 --max-posts 2 --prompt 'Repeat the exact marker from the previous turn. Do not use tools.' --expect VERIFY_GROK_HEADLESS_218`. Inspect this primary's row/endpoint and returned marker alongside the prior baseline capture. This normally needs one new primary call; do not hide an extra seed/title inside the two-POST feature budget.
- **Retain.** Cleanup after inspection; the capture and actual CLI `-c` argv must survive.
- **Code-bearing variant.** Use the proxy `gemini-code` journey when foreign native parts are the claim; a plain marker switch does not certify it.

## Gotchas

- A successful RPC alone does not prove the next request selected the new row.
- Changing HOME/GROK_HOME/cwd breaks continuation lookup. The baseline must be a real prior user turn, not seeded JSON history.
- A two-turn ACP variant on the template must fit titles in the same cap and have an adapted upstream runner; otherwise use the completed-baseline continuation.
- Proxy and first-party receipts are separate. The first-party headless marker is recorded; this switch variant remains unverified until its own target execution.
