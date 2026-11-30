# First-party profile: M4 Max grok-bot template

**UNVERIFIED-ON-THIS-MACHINE.** This is a template for the M4 Max grok-bot Mac, which has no redacted.invalid. It has limited-credit first-party OpenAI/Anthropic test keys and uses upstream grok-build with normal xAI `grok-4.7` sessions. The normal xAI lane is not a verification target here, and its credentials are not imported.

No first-party call was made from redacted.invalid. Proxy receipts do not establish first-party routing, model availability, upstream CLI/config compatibility or this Mac's paths.

## Adapt before use

Copy/adapt `profile.json` on the M4 Max, keeping it project-local. Resolve `${HOME}`, `${TMPDIR}` and `${VERIFY_GROK_CODE_WORKTREE}` for that host; update the binary/config paths and the READ/WRITE/NEVER pathspecs below. Set an exact installed version/hash once observed. Configure an ACP runner only if its `run.py` really exists and is compatible; headless smoke does not need one.

- READ: installed binary, upstream checkout, baseline operator config, selected profile and optional compatible runner.
- WRITE: only owned isolated HOME/GROK_HOME/temp directories and the named persistent evidence directory outside Git.
- NEVER: operator config, normal xAI credential/session state, nonexistent proxy/case paths, real service data, builds, installs, pushes or unapproved external calls.

The template's cheap rows are `gpt-4.1-mini` at `https://api.openai.com/v1` and `claude-haiku-4-5-20251001` at `https://api.anthropic.com/v1`. Confirm their availability and the upstream build's custom-row flags before spending credit. OpenAI uses `OPENAI_API_KEY`/Bearer; Anthropic uses `ANTHROPIC_API_KEY`/`x-api-key` with `anthropic-version: 2023-06-01`. Keys stay in environment variables, never profile values or argv.

## No proxy and no extra CA

`paths.ca` is null. The child receives neither `GROK_EXTRA_CA_BUNDLE` nor `SSL_CERT_FILE`; normal system TLS trust is used. Only the two direct rows are seeded, regardless of rows in the baseline xAI/APEX config. Default xAI/CLI catalogue fallthrough is disabled in the private config so an unsupported direct row fails instead of switching hosts or credentials.

`doctor --offline` checks both required key names for presence, binary identity, private-home ownership and no extra CA without contacting a provider. A live doctor can use each provider's authenticated models-list GET, but it is still **unverified** until run on the target. `--allow-unverified` is an explicit acknowledgment for the initial tiny proof after adapting the profile; it is not permission to exceed credit or ignore failures.

## One or two cheap calls, not a proxy battery

Every feature has a hard maximum of **two forwarded POSTs**, counting titles, retries and other auxiliary calls. A cap failure is incomplete proof; do not raise it or silently retry. Start with one headless marker turn (`--max-turns 1 --max-posts 2`). An initial title may consume the second POST. After a successful baseline, a `-c -m NEW_MODEL` marker recall is the lighter model-switch variant and usually needs one primary call.

Use the lighter variants in `features/` for CLI/continuation, model-switch and basic protocol smoke. Do not run the 300-tool/interleaved-thinking Messages stress, OpenAI native-search proxy alias battery, Gemini code execution, remote-v2 compaction trigger, baked eleven-row catalogue or nine-case proxy regression. The cheap template rows intentionally do not advertise native search. A supported direct native-search model would need a separately adapted profile, explicit credit approval and its own first-party proof, not a changed label on proxy captures.

Before attempting a two-turn ACP journey, ensure auxiliary titles fit the same two-POST cap and that the adapted upstream runner handles the real user commands. If not, use the documented one-call continuation variant from a completed baseline, or report the unmet precondition. Never bypass the real pipeline with hand-built requests or seeded history.

## Record what the target proves

Record profile file/hash, actual binary version/hash, selected model/endpoint, key-presence booleans, exact commands, primary/auxiliary requests, returned marker/state and cleanup. Only after successful target execution should the local adapted profile's status and proof notes change. Keep this published template marked `UNVERIFIED-ON-THIS-MACHINE` until then.
