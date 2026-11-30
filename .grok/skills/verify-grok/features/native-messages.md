# Native tool search on Messages rows

The proxy Messages row discovers a tool through provider BM25, executes it and reuses it in the same session. A separate stress journey proves the first usable continuation after interleaved thinking/search.

## Sub-features

- `messages-bm25`: native server search, deferred fleet schemas, no legacy bridge.
- `messages-reuse`: finance then payroll really execute in two user turns.
- `messages-interleave`: captured thinking/search/thinking followed by first-attempt 200.

## How to get to it (user POV)

Choose `$MESSAGES_SEARCH_MODEL` with `-m` or the ACP model selector; ask for a fleet lookup and continue in the same home/cwd.

## Driving it with verify-grok

Preconditions: `$VERIFY_PROFILE_KIND=proxy`, native search enabled on the selected row, fresh fleet run and doctor PASS.

- **Launch.** Set unique `NAME`/`RUN`; run `python3 -B "$VERIFY" init --profile "$PROFILE" --name "$NAME" --fixture fleet` and doctor.
- **Reuse.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey messages-reuse --model "$MESSAGES_SEARCH_MODEL" --max-posts 12`. Require native pair, deferred schemas, bridge absence, both fresh fixture results and no search in turn two.
- **Stress.** In another fleet run use `--journey messages-interleave --model "$MESSAGES_SEARCH_MODEL" --effort max --max-posts 12`. Require an observed interleave and its first next primary 200; unobserved is not PASS.
- **First-party lighter variant — UNVERIFIED.** On the adapted template use `python3 -B "$VERIFY" headless --run "$RUN" --label messages-smoke --model "$ANTHROPIC_MODEL" --max-turns 1 --max-posts 2 --prompt 'Reply with exactly MESSAGES-PROFILE-OK. Do not use tools.' --expect MESSAGES-PROFILE-OK`. This verifies direct Messages routing/terminal/answer, **not BM25**. A real direct native-search trial needs a supported model/role and separately approved tiny budget; the cheap template does not advertise search.

## Gotchas

- The 300-tool reuse/stress battery requires the proxy profile and exceeds the template's two-POST budget.
- Initial title calls are auxiliary but consume budget. Never use the first POST as the first user inference.
- Original max-effort and reuse commands/receipts are indexed by the proxy profile; they do not prove direct Anthropic behavior.
- Haiku/refprobe, arbitrary text/redacted-thinking fidelity and Selected cutover are distinct claims, not certified here.
