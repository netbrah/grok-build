# Native tool search on Responses rows

The proxy Responses row discovers and executes refprobe through provider-native **client-executed** search, then recalls its actual result from the same session.

## Sub-features

- `responses-client`: declaration has `execution: client`.
- `responses-carrier`: actual search call and client output survive the next send.
- `responses-result`: refprobe executes and returned text is recalled.

## How to get to it (user POV)

Select `$RESPONSES_SEARCH_MODEL` with `-m` or ACP, ask for a cluster probe, then continue with the same conversation.

## Driving it with verify-grok

Preconditions: proxy profile, native-search-enabled Responses row, fresh refprobe run and doctor PASS.

- **Launch.** Run `python3 -B "$VERIFY" init --profile "$PROFILE" --name "$NAME" --fixture refprobe` and doctor.
- **Drive.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey responses-client --model "$RESPONSES_SEARCH_MODEL" --max-posts 12`.
- **Prove.** Run `python3 -B "$VERIFY" evidence --run "$RUN" --check responses-client`. Require typed search call/output, actual fixture result, `store:false`, complete 200 streams and recalled probe text; cleanup preserves carriers.
- **First-party lighter variant — UNVERIFIED.** Run `python3 -B "$VERIFY" headless --run "$RUN" --label responses-smoke --model "$OPENAI_MODEL" --max-turns 1 --max-posts 2 --prompt 'Reply with exactly RESPONSES-PROFILE-OK. Do not use tools.' --expect RESPONSES-PROFILE-OK` on the adapted direct template. Require the direct row's primary request, terminal and answer. The cheap row deliberately disables native search; this is **protocol smoke, not search parity**.

## Gotchas

- The full proxy client-search journey is not OpenAI hosted execution and is not enabled in the first-party template.
- A local 300-tool index is not 300 top-level Responses schemas; use the typed output/call oracle, not Messages counts.
- A supported direct native-search model needs its own adapted role/capability and credit approval; never relabel proxy receipts.
- Prior user journeys and A/B results are linked from the proxy profile; fresh wrapper coverage is in `PROOF.md`.
