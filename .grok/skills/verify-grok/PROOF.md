# verify-grok generation proof

Date: 2026-11-30 UTC (2026-11-29 on the origin Mac). Worktree: `grok-verify-skill`, branch `feat/verify-grok-skill`, base `e5a5ce0fe30a8a8a5f7c6dfe3b546e7ef2f6dbdd`.

The installed binary resolves to `/Users/redacted.invalid/.local/bin/grok-responses-e5a5ce0f-createdat-14cf2bb7b50b.bin`, version `grok 1.0.45 (e5a5ce0fe30a)`, SHA-256 `14cf2bb7b50b6eea8efa7506e4d7afd3f06b2b65e38d1b9227c58790053d947b`. No Cargo/build, installation, operator-config edit or push was performed. The harness discovered the new `verify-grok` frontmatter at its project-local path.

## Cold installed-binary proof

Evidence: `/Users/redacted.invalid/grok-verify-evidence/cold-gemini-20261130T040809Z/`.

The generated instructions were read and executed: `init --fixture refprobe`, `doctor`, `acp --journey gemini-code --max-posts 8 --timeout 180`, `evidence --check gemini-code`, `cleanup`, then the same evidence check and credential sweep after teardown.

- Doctor PASS: installed SHA/version, owned empty homes/cwd outside Git, original Cargo/Rustup homes, private CA, key presence and authenticated proxy `/v1/models` HTTP 200.
- Three completed **primary** requests: Gemini `req-0003` and `req-0004`, then Opus `req-0005`. All returned HTTP 200 and complete wire terminals. Metadata `req-0001` and title-only `req-0002` were excluded, not numbered as user turns.
- The first native response contains two actual provider executions with `OUTCOME_OK`, each returning `5736396\n`. All four code/result parts replay identically on the second user turn, including IDs/signatures. The two follow-ups return 5736413.
- Opus uses Messages with no executableCode/codeExecutionResult/thoughtSignature fields. It returned the right integer **but incorrectly claimed no code had run**. The captured provider outcomes contradict that statement; narrative/provenance accuracy is not certified by the wire proof.
- Cleanup removed `/private/tmp/verify-grok-4st7r6hf`; source config and installed binary hashes stayed unchanged. Offline evidence remained PASS after cleanup.

The first launch attempt failed before any live call because two Qwen aliases share a wire model across Responses and Messages. Routing is now model/**backend** qualified; a regression test covers it. That failed attempt's temp root was cleaned and its failure receipt retained at `cold-gemini-20261130T035840Z`.

## Deliberately broken scenario and restoration

Evidence: `/Users/redacted.invalid/grok-verify-evidence/broken-code-20261130T041247Z/`.

- Initialized a private config with `--without-code-execution gemini-3.8-flash`; the operator file was not edited.
- The real headless `-m gemini-3.8-flash -p` marker turn returned 200, a complete stream and the correct marker. The feature checker exited **1**, failing **only `codeExecution_declared`**. This was a caught feature break, not an auth/transport/side-call failure.
- `configure --model gemini-3.8-flash --key server_tools --value '"code_execution"'` restored the private selection. The actual `-c` continuation recalled `VERIFY_GROK_HEADLESS_218`; declaration evidence returned PASS/exit 0.
- Cleanup removed `/private/tmp/verify-grok-8hx0a8tq`; the restored capture still passes offline. The failed capture remains separately labeled `drives/broken`.
- The nine-case `redteam` **preflight** ran in this home: all nine exact files were present at the external coordinator case root, with runner/case hashes recorded. `--execute` was not run.

Across the cold and broken/restored journeys there were five primary inference POSTs and two title POSTs. Metadata GETs are recorded separately; no repeated live battery was used to prove the skill.

## Baked rows and windows, no inference prompts

Evidence: `/Users/redacted.invalid/grok-verify-evidence/baked-zero-turn-20261130T043002Z/`.

`init --baked --fixture refprobe`, doctor, `models`, and `acp --journey baked-windows --max-posts 1 --timeout 90` ran on the installed binary. PASS: exactly eleven bundled IDs, no `-1m` aliases, all eleven advertised defaults/menus, and successful Opus selections at 262144/500000/1000000. There were **zero POSTs** and one metadata GET. Cleanup removed `/private/tmp/verify-grok-b6pe3m5o`; the proof survived.

The first window attempt selected all three windows successfully but failed the default-value oracle: output metadata uses `totalContextTokens`, while `contextWindow` is the selection input. The corrected public-field check was grounded in the capture and `config.rs::acp_model_meta`, then the whole zero-prompt recipe reran. The failed attempt remains at `baked-zero-turn-20261130T041639Z`, with its temp root removed.

## Verification and hygiene

- Eleven deterministic offline helper tests pass, including three-wire body forwarding, native path model extraction, title/recap/dashboard filtering, duplicate wire-model/backends, owned cleanup/process groups, both fixture protocols, literal sweeps, failed execution/wrong integer rejection, and actual window metadata shape.
- Python AST/CLI-help checks, feature-map frontmatter/section checks, and whitespace checks pass. All seven feature files have the required four headings.
- The final checker additionally requires successful execution outcomes, digit-bounded answers and **actual user-turn boundaries** for replay. It was rerun against the retained cold/restored real captures without repeating inference. The baked recipe ran on the final helper logic. Driver/helper hashes and external runner/case hashes are recorded in the receipts.
- Case-insensitive sk/JWT/long-Bearer and all-environment literal credential sweeps pass, including the mandatory proxy key loaded through a removed 0600 pattern file. Raw request/response/session artifacts remain outside Git; only this skill, helper source, map and sanitized report are committed.

## Not proved by this generation

The native Messages/Responses search journeys, both compaction engines, plain-marker switch and full nine-case **execution** are seeded from the cited campaign receipts but were not freshly rerun through these wrappers. Baked Gemini code execution has the prior e5a5ce0f receipt; the fresh Gemini execution proof used the sanitized operator row, not the bake.

Linux/fleet and grok-bot Mac execution, direct first-party routing, TUI/desktop behavior, real fleet MCP mutations, inherited child execution, every Gemini row, 1M-filled capacity, arbitrary text/redacted-thinking fidelity and the wider Cargo GATE remain unverified/out of scope. Each host still needs its installed binary, provisioned CA/credential, operator config and the appropriate redteam tree; documented path overrides supply them. Model narrative accuracy is explicitly not a proof oracle.
