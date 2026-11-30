# Gemini native backend and code execution

A Gemini user runs provider-hosted Python, follows up using the executed result, then switches the same conversation to Opus without leaking Gemini code/signature parts.

## Sub-features

- `gemini-native`: the URL is the native `/v1beta/models/MODEL:streamGenerateContent` route.
- `gemini-code`: `codeExecution` is declared and the provider returns actual executable code/result parts.
- `gemini-replay`: IDs, signatures and ordered code parts are equal on the second native request.
- `gemini-opus`: the third turn answers correctly on Messages with no foreign Gemini fields.

## How to get to it (user POV)

Select `gemini-3.8-flash` with `-m` or the ACP session model. Ask for native Python computation, ask a follow-up, then choose `claude-opus-5.5` through ACP `session/set_model`.

## Driving it with verify-grok

Preconditions: fresh default run, source Gemini row is `generate_content` with `server_tools = "code_execution"`, doctor PASS. The bundled refprobe may be present but must not be used for this computation.

- **Run all three turns.** Execute `python3 -B "$VERIFY" acp --run "$RUN" --journey gemini-code --max-posts 8 --timeout 180`. It computes the prime sum below 10000 (5736396), follows with +17 (5736413), then asks Opus to recall 5736413.
- **Prove.** Execute `python3 -B "$VERIFY" evidence --run "$RUN" --check gemini-code`. Require actual native execution output, exact code-part replay including IDs/signatures, correct answers, first-attempt completed 200 streams and no `executableCode`, `codeExecutionResult` or `thoughtSignature` on Opus.
- **Teardown.** Run cleanup, then the same offline evidence command. PASS must survive removal of the temporary home.

## Gotchas

- Gemini does not carry the model in `body.model`; use the captured URL-derived model and primary index.
- A `session_title`-only native call is auxiliary even when it uses the same Gemini URL. Its missing code declaration is not a failed user turn.
- The original three-turn commands ran in `.scratch/gemini-code-exec/live_proof.py`, documented in `GEMINI-CODE-EXEC-r1.md`. The generated skill's fresh installed-binary proof is recorded in `PROOF.md`.
- Other Gemini rows, inherited-child execution, 1M-filled context capacity, TUI rendering and first-party direct routing are not inferred from this one row.
