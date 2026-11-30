# Compaction: local fallback and remote-v2

The full proxy journey compacts a tool-using conversation, then performs a fresh probe without losing its native search/deferral surface.

## Sub-features

- `compact-local`: captured 8192 cap selects local replacement, not an invalid native trigger.
- `compact-remote`: supported cap permits actual remote-v2 trigger/output.
- `compact-continue`: next primary preserves search/deferral/store policy and executes the new probe.

## How to get to it (user POV)

In a session using `$OPENAI_MODEL`, discover/call refprobe with `version`, run `/compact`, then ask for `help`. ACP carries the real slash command.

## Driving it with verify-grok

Preconditions: proxy profile, fresh refprobe run and doctor PASS. Choose one scenario; environment selection is separate.

- **Local.** Run `python3 -B "$VERIFY" init --profile "$PROFILE" --name "$NAME" --fixture refprobe --scenario compaction-local`, doctor, then `python3 -B "$VERIFY" acp --run "$RUN" --journey compaction-local --max-posts 12`.
- **Remote.** In another run choose `--scenario compaction-remote`, then `--journey compaction-remote --max-posts 12`. Retain the existing cap; a below-minimum cap is not silently widened.
- **Prove.** Run `python3 -B "$VERIFY" evidence --run "$RUN"`. Require a successful nonempty local artifact/no trigger, or native input trigger plus actual provider compaction output. Preserve cap/search/deferral/store policy and fresh `version`/`help` execution. Cleanup retains artifacts.
- **First-party lighter variant — UNVERIFIED target-side adaptation.** Generic upstream local compaction can be checked on an already completed cheap baseline: use the adapted compatible ACP runner to send `/compact Preserve the previous marker` once, then at most one marker-recall prompt. Require the actual nonempty compaction artifact and retained marker, with no proxy trigger assumption. Keep the profile's two-POST cap including auxiliaries. The full named proxy scenarios are intentionally disabled in the template; if runner/history/title behavior is not adapted, report the unmet precondition rather than run them.

## Gotchas

- Remote-v2 here is a streaming Responses request with a trailing input trigger, not a generic direct-provider compact endpoint.
- The supported read-file deferral control does not prove top-level MCP deferral on every provider.
- A plain answer saying “compacted” is not proof; inspect the artifact and next request.
- Proxy source receipts are indexed in its profile; none establish direct-provider compaction behavior.
