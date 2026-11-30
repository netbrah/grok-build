# First-party profile: M4 Max grok-bot template

**VERIFIED** for one headless marker on `gpt-6.1-sol` at `https://api.openai.com/v1/responses`. This is the M4 Max grok-bot Mac, which has no <corp proxy>. It has limited-credit first-party OpenAI/Anthropic test keys and uses upstream grok-build with normal xAI `grok-4.7` sessions. The normal xAI lane is not a verification target here, and its credentials are not imported. Tool search, continuation, model switch, and Anthropic remain unverified.

No first-party call was made from <corp-mac>. Proxy receipts do not establish first-party routing, model availability, upstream CLI/config compatibility or this Mac's paths.

## Adapt before use

Copy/adapt `profile.json` on the M4 Max, keeping it project-local. Resolve `${HOME}`, `${TMPDIR}` and `${VERIFY_GROK_CODE_WORKTREE}` for that host; update the binary/config paths and the READ/WRITE/NEVER pathspecs below. Set an exact installed version/hash once observed. Configure an ACP runner only if its `run.py` really exists and is compatible; headless smoke does not need one.

- READ: installed binary, upstream checkout, baseline operator config, selected profile and optional compatible runner.
- WRITE: only owned isolated HOME/GROK_HOME/temp directories and the named persistent evidence directory outside Git.
- NEVER: operator config, normal xAI credential/session state, nonexistent proxy/case paths, real service data, builds, installs, pushes or unapproved external calls.

The OpenAI row is `gpt-6.1-sol` at `https://api.openai.com/v1`. `gpt-4.1` and `gpt-4.1-mini` are superseded legacy catalogue entries, not baked rows, and are not eligible smoke rows. The live mini drive returned 400 on `reasoning.summary` and on the `use_tool` schema, so it never executed tool search. The baked catalogue default is `gpt-6.1-terra`, which advertises `supports_search_tool`; that row was not driven. `gpt-6.1-sol` also advertises tool search in the bake, but this proof left `supports_search_tool` false and did not exercise it. The Anthropic row remains `claude-haiku-4-5-20251001` at `https://api.anthropic.com/v1` and is unverified. OpenAI uses `OPENAI_API_KEY`/Bearer; Anthropic uses `ANTHROPIC_API_KEY`/`x-api-key` with `anthropic-version: 2023-06-01`. Keys stay in environment variables, never profile values or argv.

## No proxy and no extra CA

`paths.ca` is null. The child receives neither `GROK_EXTRA_CA_BUNDLE` nor `SSL_CERT_FILE`; normal system TLS trust is used. Only the two direct rows are seeded, regardless of rows in the baseline xAI/APEX config. Default xAI/CLI catalogue fallthrough is disabled in the private config so an unsupported direct row fails instead of switching hosts or credentials.

`doctor --offline` checks both required key names for presence, binary identity, private-home ownership and no extra CA without contacting a provider. A live doctor can use each provider's authenticated models-list GET, but it is still **unverified** until run on the target. `--allow-unverified` is an explicit acknowledgment for the initial tiny proof after adapting the profile; it is not permission to exceed credit or ignore failures.

## One or two cheap calls, not a proxy battery

Every feature has a hard maximum of **two forwarded POSTs**, counting titles, retries and other auxiliary calls. A cap failure is incomplete proof; do not raise it or silently retry. Start with one headless marker turn (`--max-turns 1 --max-posts 2`). An initial title may consume the second POST. After a successful baseline, a `-c -m NEW_MODEL` marker recall is the lighter model-switch variant and usually needs one primary call.

Use the lighter variants in `features/` for CLI/continuation, model-switch and basic protocol smoke. Do not run the 300-tool/interleaved-thinking Messages stress, OpenAI native-search proxy alias battery, Gemini code execution, remote-v2 compaction trigger, baked eleven-row catalogue or nine-case proxy regression. The cheap template rows intentionally do not advertise native search. A supported direct native-search model would need a separately adapted profile, explicit credit approval and its own first-party proof, not a changed label on proxy captures.

Before attempting a two-turn ACP journey, ensure auxiliary titles fit the same two-POST cap and that the adapted upstream runner handles the real user commands. If not, use the documented one-call continuation variant from a completed baseline, or report the unmet precondition. Never bypass the real pipeline with hand-built requests or seeded history.

## Record what the target proves

Record profile file/hash, actual binary version/hash, selected model/endpoint, key-presence booleans, exact commands, primary/auxiliary requests, returned marker/state and cleanup. Only after successful target execution should the local adapted profile's status and proof notes change.

The passing run is `evidence_runs.headless_sol` (`/Users/op/grok-verify-evidence/first-party-sol-20261130T094902Z`). The adapted profile loaded for that run was `/tmp/vf-live-first-party-sol-profile.json`, sha256 `cd306fc4a60947e03ee59373f70e5ace190ff98e45bbce2a133c4430fecba048`, status still `UNVERIFIED-ON-THIS-MACHINE` at execution time. Binary `grok 1.0.45 (f8d726aafb24)`, sha256 `fdf3e9f1a2156bafb174279719137b7b1c3077c07acd3a06b855d09038e02438`. Model `gpt-6.1-sol`, endpoint `https://api.openai.com/v1/responses`. Key presence: `OPENAI_API_KEY=true`, `ANTHROPIC_API_KEY=true`. One primary POST returned HTTP 200 and `VERIFY_GROK_HEADLESS_218`. One title POST returned HTTP 200 with `BrokenPipeError` and `complete: false`. One metadata GET `/` returned HTTP 421. Forwarded POST count was 2. Doctor metadata GETs were separate and both returned 200. Cleanup removed the temp root, evidence survived, and the sweep of the skill plus the run found 0 hits. The failed `gpt-4.1-mini` attempt is `evidence_runs.headless_mini_failed` and is not verification.
