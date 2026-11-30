# Baked-catalogue fallback

The full proxy/APEX proof lists its eleven bundled rows, selects their real window menus and checks the baked native declaration without semantic row overrides.

## Sub-features

- `bake-rows`: exact bundled IDs, no separate `-1m` aliases.
- `bake-windows`: actual defaults/menus and accepted window selections.
- `bake-native`: configured baked native execution declaration.

## How to get to it (user POV)

Run `grok models`, choose a model/window through ACP and ask the profile's native row for code execution. Model/catalogue paths come from the profile.

## Driving it with verify-grok

Preconditions: proxy profile with baked support, new empty private home/cache and doctor PASS. Only transport redirects may override bundled rows.

- **Launch/rows.** Run `python3 -B "$VERIFY" init --profile "$PROFILE" --name "$NAME" --baked --fixture refprobe`, doctor, then `python3 -B "$VERIFY" models --run "$RUN"`. Compare actual output to the profile's pinned catalogue, not a source count alone.
- **Windows.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey baked-windows --model "$BAKED_WINDOW_MODEL" --max-posts 1`. Require real public defaults/menus and all supported selections; no inference prompt is sent.
- **Native declaration.** Use `python3 -B "$VERIFY" headless --run "$RUN" --label baked-native --model "$GEMINI_MODEL" --check gemini-declaration --max-posts 2 --prompt 'Reply with exactly BAKED-NATIVE-OK. Do not use client tools.' --expect BAKED-NATIVE-OK`. The full code/replay journey is a separate proxy budget.
- **First-party lighter variant — UNVERIFIED.** On the adapted template run `python3 -B "$VERIFY" models --run "$RUN"` and inspect actual direct-row availability/identity. This is metadata-only smoke, not APEX eleven-row/window/native parity. `--baked` is deliberately refused in that template.

## Gotchas

- Removing one remote catalogue setting is insufficient; the profile disables both catalogue fallthrough endpoints and strips semantic row overrides.
- Output default is `totalContextTokens`; selection input is `contextWindow`. Do not confuse them.
- Menus/selections do not certify filled-context capacity. Proxy commands/receipts and exact paths are owned by its profile.
