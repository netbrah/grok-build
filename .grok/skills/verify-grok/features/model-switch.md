# Model switch

A user changes the selected model without starting a different conversation, and the new model answers using actual prior user history.

## Sub-features

- `switch-accepted`: ACP returns a successful `session/set_model` verdict.
- `switch-used`: a primary request actually uses the new model and recalls the prior marker.
- `switch-native-code`: Gemini → Opus strips foreign code/signature parts, covered by the Gemini journey.

## How to get to it (user POV)

Select a model with `-m` at launch. In an ACP client change the session model with `session/set_model`; the CLI equivalent is continuing the same cwd/session with `-c -m NEW_MODEL`.

## Driving it with verify-grok

Preconditions: a fresh default/refprobe run, both model rows reachable, doctor PASS. The default switch is Sol → Opus.

- **Drive.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey model-switch --max-posts 6`. Override the starting row with `--model` or target with `--to-model` when that row is configured.
- **Prove.** Run `python3 -B "$VERIFY" evidence --run "$RUN" --check model-switch`. Require successful switch RPC, primary requests on two rows, completed 200 streams and the new row's recalled `VERIFY_GROK_SWITCH_218`. Cleanup, then recheck the same evidence.
- **Code-bearing switch.** Use `--journey gemini-code` instead when foreign code/signature stripping is the feature under test; a plain marker switch does not certify it.

## Gotchas

- Changing cwd or GROK_HOME creates a different continuation lookup; keep both fixed.
- A successful RPC alone does not prove the next wire request used the new model.
- Real cross-wire switching ran in the three-turn `GEMINI-CODE-EXEC-r1.md` proof. The plain marker wrapper is seeded coverage; its fresh status is in `PROOF.md`.
