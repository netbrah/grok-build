# Baked-catalogue fallback

Without a usable remote catalogue, a user still sees the eleven bundled rows, selects their real context-window menus, and can use Gemini's baked native code execution.

## Sub-features

- `bake-rows`: exactly eleven bundled IDs, no separate `-1m` aliases.
- `bake-windows`: advertised default windows/menus and supported Opus window selections come from the real binary.
- `bake-gemini`: the baked Gemini row emits `codeExecution` without a semantic config override.

## How to get to it (user POV)

Run `grok models`; choose a model/window in an ACP client (`session/set_model` with `_meta.contextWindow`); then ask Gemini for native code execution. No Rust build or remote catalogue substitute is involved.

## Driving it with verify-grok

Preconditions: new `--baked` run, empty private HOME/cache, doctor PASS. Only transport redirects may override bundled rows.

- **Launch.** Set `NAME="baked-$(date -u +%Y%m%dT%H%M%SZ)"`, `RUN="$HOME/grok-verify-evidence/$NAME"`; run `python3 -B "$VERIFY" init --name "$NAME" --baked --fixture refprobe` and doctor.
- **Rows.** Run `python3 -B "$VERIFY" models --run "$RUN"`. Require the eleven expected IDs from the installed binary's actual output, not a count from source JSON alone.
- **Windows.** Run `python3 -B "$VERIFY" acp --run "$RUN" --journey baked-windows`. `baked-windows.json` compares real ACP model metadata to the pinned bake and records successful Opus selections at 262144, 500000 and 1000000. No inference prompt is sent.
- **Gemini.** Run `python3 -B "$VERIFY" headless --run "$RUN" --label baked-gemini --model gemini-3.8-flash --check gemini-declaration --prompt 'Reply with exactly BAKED-GEMINI-OK. Do not use client tools.' --expect BAKED-GEMINI-OK`. For actual execution/replay rather than declaration, run the full `gemini-code` journey. Cleanup preserves both kinds of proof.

## Gotchas

- Removing `models_base_url` alone does not force this path. Both `xai_api_base_url` and `cli_chat_proxy_base_url` are disabled, with remote environment overrides excluded. Never add `api_backend`, windows or `server_tools` to a baked row override.
- The eleven-row fallback and native Gemini command ran in `.scratch/catalogue-flip/bake_live.py`, documented in `CATALOGUE-FLIP-r1.md`. Failed endpoint attempts are not acceptance evidence.
- The displayed default is `_meta.totalContextTokens`; `_meta.contextWindow` is the selection input, not the default output field. The generated helper's row/menu/selection proof ran without inference prompts; see `PROOF.md`.
- Window menus/selections are not evidence of a 1M-filled live context or every Gemini row's execution capacity.
