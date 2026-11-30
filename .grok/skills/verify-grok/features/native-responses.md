# Native tool search on Responses rows

A Sol, Luna or Terra user discovers and executes the inert cluster probe through provider-native, **client-executed** search, then recalls the actual result from the same session.

## Sub-features

- `responses-client`: declaration is `tool_search` with `execution: client`.
- `responses-carrier`: an actual `tool_search_call` and client `tool_search_output` survive the next send.
- `responses-result`: refprobe really executes and its returned text is recalled.

## How to get to it (user POV)

Select `gpt-6.1-sol`, `gpt-6-luna` or `gpt-6.1-terra` with `-m`, then ask for a cluster probe. Headless follow-up uses `-c`; the mapped repeatable path uses ACP user turns.

## Driving it with verify-grok

Preconditions: native search enabled on a Responses row; a fresh `--fixture refprobe` run; doctor PASS. The default journey uses Sol.

- **Launch.** Set a unique `NAME` and `RUN`; run `python3 -B "$VERIFY" init --name "$NAME" --fixture refprobe` and doctor.
- **Drive.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey responses-client --max-posts 12`. Add `--model gpt-6-luna` or `--model gpt-6.1-terra` for the corresponding row.
- **Prove.** Run `python3 -B "$VERIFY" evidence --run "$RUN" --check responses-client`. Require real typed call/output items, fixture execution, `store:false`, completed 200 streams and the recalled `probe ok: cluster=vsim command=version` text. Cleanup preserves the carrier captures.

## Gotchas

- This is not OpenAI hosted execution. The harness answers the search call; no claim about a not-yet-shipped hosted mode is made.
- The 300-tool index need not ride as 300 top-level Responses schemas. Definitions appear in the bounded client output; do not use the Messages declaration-count oracle here.
- These user journeys ran through the native Sol/Luna/Terra two-turn cases in `NATIVE-SEARCH-FIX-r1.md`; the bridge/client comparison also ran in `TOOLSEARCH-AB-MIN-r1.md` r2. Their fresh wrapper rerun status is in `PROOF.md`.
