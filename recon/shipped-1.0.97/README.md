# Shipped Grok Build 1.0.97 vs this tree

A static inventory of the shipped `grok` 1.0.97 alpha binary, compared with this fork's `main` (`2bdd1d6`, which matches `xai-org/grok-build` "Synced from monorepo", 2026-09-29). It is documentation only. No crate, build file or compiled-in doc changes.

- Artifact: `https://x.ai/cli/grok-1.0.97-linux-x86_64`, byte-identical to npm `@xai-official/grok-linux-x64@1.0.97` (`bin/grok.br`)
- SHA-256: `35a69ef3d4d480e5c4cae199fe07c39eaa9610cf7a6b5227d77a22f4a2b50270` (210,157,056 bytes)
- Method: the binary was never executed. The data comes from `.rodata` strings (panic and tracing source paths, cargo registry paths, `include_str!` docs) plus ELF metadata. The extractor and the 1.0.96 baseline are in the private [netbrah/grok-build-recon](https://github.com/netbrah/grok-build-recon) at `481a667`. Reproduce with `python3 tools/recon.py 1.0.97`.

## Files

| File | What it holds |
|---|---|
| `identity.json` | Hash, toolchain (rustc 1.94.0 `4a4ef493e`, LLD 14), ELF sections. The binary is stripped, with no symbols and no `.dep-v0` |
| `crates_vs_upstream.txt` | 95 crates seen in the binary. `NEW` means not in this tree (19). `NOPATH` means the crate is in this tree but no path survived (26); that is not proof it was removed |
| `source_files_new.txt` | 613 embedded source paths not present here (1,089 match) |
| `dependencies.tsv` | Third-party crates from registry paths vs `Cargo.lock`: 419 same, 44 changed, 8 new |
| `env_vars.txt` | `GROK_*` variables; `NEW` marks 67 not referenced in this tree |
| `acp_ext_methods.txt` | `x.ai/*` ACP extension method strings; `NEW` marks 246 not in this tree |
| `prompt_presence.json` | Verbatim-line check of `templates/*.md`. The public base, subagent and apply-patch prompts are 0% present |
| `docs_diff/` | Unified diffs of the 28 compiled-in user-guide pages against `crates/codegen/xai-grok-pager/docs/user-guide/`, including the new `28-moving-from-rhai-workflows.md` |
| `docs_summary.json` | Per-page bytes and added/removed line counts |

## What this means for the fork

Tags: `[binary]` = string observed, `[docs]` = xAI's compiled-in user guide, `[inference]` = needs a runtime check.

- **Upstream has stopped publishing most of the product.** `[binary]` The new crates `grove*` (6), `xai-grok-leader`, `xai-agent-host-{state,transport}`, `xai-grok-cursor`, `xai-grok-cursor-worker`, `xai-grok-memory-server`, `xai-grok-login-store`, `xai-grok-agent-config`, `xai-grok-grove-dataplane`, `xai-grok-feedback-client`, `xai-libgit2-extensions`, `xai-repo-changes` and `xai-identity-sdk` have no source here. Rebasing onto a future sync will be large.
- **Prompts are now delivered by the server.** `[binary]` The binary has `xai-grok-bundle` sync against `cli-chat-proxy`, with personas, roles, agents, skills and workflows. Only a fallback system prompt is compiled in. `[inference]` A fork that ships `templates/prompt.md` is diverging from shipped behavior.
- **There are two runtimes.** `[docs]` The "shell route" is this tree's Rhai and depth-1 loop. The "daemon route" adds JS workflow modules (`.grok/workflows/*.js`), an `Execute` cell, `SendToAgent`, depth-5 nesting and a shared leader daemon. See `docs_diff/28-*` for the Rhai to JS migration.
- **Cursor runs both as compat and as a worker.** `[binary]+[docs]` There is an in-process Cursor tool surface; `[compat.cursor]` imports for rules, skills, `mcp.json` and `hooks.json`; and `grok worker {start,controller,debug,self-test}`, which acts as a Cursor self-hosted Cloud Agents worker (`cursor_worker.*` config, `x-worker-*` headers, a hub-minted `/v1/cursor/session`).
- **Providers expanded.** `[docs]` The diffs add a native Anthropic Messages backend, AWS Bedrock (Mantle), the Auto-review permission mode and hashline tools. The fork's own Messages and Responses work (PRs #14–#18) should be checked against `docs_diff/11-custom-models.md.diff` and `26-config-reference.md.diff`.

Not covered here: darwin, windows and arm64 builds; the server bundle contents, which need an authenticated session; the agent-host build and the rumored "alpha-unified" channel, which the public installer does not offer.
