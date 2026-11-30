# Gemini native backend and code execution

A proxy Gemini user runs hosted Python, follows up using its result and switches the same conversation to the profile's Messages target without leaking native code/signature parts.

## Sub-features

- `gemini-native`: native URL-based model routing.
- `gemini-code`: declaration plus successful provider code/result parts.
- `gemini-replay`: ordered code parts, IDs and signatures survive the second user turn exactly.
- `gemini-switch`: the third turn answers correctly without foreign native fields.

## How to get to it (user POV)

Choose `$GEMINI_MODEL`, ask for native Python, follow up, then select `$SWITCH_TO_MODEL` through ACP `session/set_model`.

## Driving it with verify-grok

Preconditions: proxy profile, configured native backend/code execution, fresh run and doctor PASS. The inert refprobe may exist but must not do the computation.

- **Launch.** Use `python3 -B "$VERIFY" init --profile "$PROFILE" --name "$NAME" --fixture refprobe` and doctor.
- **Three turns.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey gemini-code --model "$GEMINI_MODEL" --to-model "$SWITCH_TO_MODEL" --max-posts 8 --timeout 180`. Expected arithmetic is 5736396, then 5736413, then recalled 5736413.
- **Prove/retain.** Run `python3 -B "$VERIFY" evidence --run "$RUN" --check gemini-code`, cleanup, then recheck. Require successful execution outcomes, exact actual-turn replay, complete 200 streams, answers and no foreign code/signature keys on the switched wire.
- **First-party template.** Unsupported: its two test-key providers and upstream row set do not include this native backend. Do not substitute OpenAI code execution, normal xAI sessions or a hand-built request and call that Gemini proof.

## Gotchas

- Gemini's model is in the URL, not `body.model`; title-only calls share that URL but are not user turns.
- The full three-turn path needs the proxy budget, not the template's two-POST cap.
- Original commands/receipt locations are owned by the proxy profile; `PROOF.md` separates fresh versus inherited checks.
- Correct arithmetic/wire replay does not certify model narrative accuracy, inherited children, every row, TUI or filled-context capacity.
