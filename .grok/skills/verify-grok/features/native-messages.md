# Native tool search on Messages rows

An Opus or Sonnet user discovers a tool through provider-hosted BM25, executes it, then reuses it in the same session without another discovery. A separate stress journey proves a usable first continuation after interleaved thinking/search.

## Sub-features

- `messages-bm25`: native server search with full deferred fleet schemas and no legacy bridge.
- `messages-reuse`: finance then payroll are actually looked up in two user turns.
- `messages-interleave`: observed thinking/search/thinking followed by first-attempt HTTP 200.

## How to get to it (user POV)

Choose `claude-opus-5.5` or `claude-sonnet-5.5` with `grok -m MODEL -p PROMPT`; continue with `-c` in the same cwd/home. An ACP client reaches the same feature through the selected session model and user prompts.

## Driving it with verify-grok

Preconditions: the selected operator row uses Messages and enables native search; init a fresh run with `--fixture fleet`. Do not toggle capabilities just to hide an unmet precondition.

- **Launch.** Set `NAME="messages-$(date -u +%Y%m%dT%H%M%SZ)"`, `RUN="$HOME/grok-verify-evidence/$NAME"`; run `python3 -B "$VERIFY" init --name "$NAME" --fixture fleet` and `python3 -B "$VERIFY" doctor --run "$RUN"`.
- **Reuse.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey messages-reuse --max-posts 12`. Require the native call/result pair, deferred MCP schemas, no bridge, finance/payroll fixture calls, both returned check tokens and no search in turn two.
- **Stress.** In another fresh fleet run, execute `python3 -B "$VERIFY" acp --run "$RUN" --journey messages-interleave --effort max --max-posts 12`. `--model claude-sonnet-5.5` selects the Sonnet control. Require a captured interleave and its first next primary request returning 200; an unobserved interleave is not proof.
- **Retain proof.** Run `python3 -B "$VERIFY" evidence --run "$RUN"`, then cleanup. Read parsed server blocks and actual fixture results, not a usage counter.

## Gotchas

- Initial title calls can be the first POST. The primary helper excludes them.
- The original max-effort 300-tool commands and first-attempt results ran in `CATALOGUE-FLIP-r1.md`; two-turn `-p`/`-c` reuse ran in `TOOLSEARCH-AB-MIN-r1.md` under the campaign's `items/ship-gemini-merge` directory. Their fixtures are the source of this bundled fleet fixture.
- Haiku's original refprobe proof is distinct from this fleet stress recipe. Arbitrary text/redacted-thinking fidelity and Selected cutover are not certified by this check.
