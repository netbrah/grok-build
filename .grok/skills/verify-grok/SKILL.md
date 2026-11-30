---
name: verify-grok
description: Drive the installed APEX grok CLI and ACP harness in an isolated home, capture real Responses, Messages and Gemini traffic, and prove features or regressions. Use for /verify-grok, live grok verification, native tool search, compaction, model switching, Gemini code execution, or baked-catalogue checks.
---

# Verify Grok

Read [the feature index](features/README.md) first. This skill drives the **installed binary**, not Cargo or a hand-built HTTP request. Live inference spends tokens; select one feature and a bounded budget. Never build, install, push, edit the operator config, or run the full regression set just to test this skill.

## Launch

Prerequisites: macOS or Linux, Python 3.11+, an installed `grok`, a provisioned redacted.invalid CA bundle, and `CODEX_LLM_PROXY_KEY` in the environment. Do not print the key. The Mac build pin is `grok 1.0.45 (e5a5ce0fe30a)`, SHA-256 `14cf2bb7b50b6eea8efa7506e4d7afd3f06b2b65e38d1b9227c58790053d947b`. Linux binaries have platform-specific hashes; the helper records their actual hash and requires the same version/revision.

From a trusted checkout containing this skill:

```sh
SKILL="$(git rev-parse --show-toplevel)/.grok/skills/verify-grok"
VERIFY="$SKILL/helpers/verify_grok.py"
NAME="cold-gemini-$(date -u +%Y%m%dT%H%M%SZ)"
RUN="$HOME/grok-verify-evidence/$NAME"
python3 -B "$VERIFY" init --name "$NAME" --fixture refprobe
python3 -B "$VERIFY" doctor --run "$RUN"
```

`READY` means the sanitized config, CA, sole inert MCP fixture and empty working directory exist; **doctor PASS** makes it worth driving. Each drive binds its own loopback recorder to port 0, then starts the real binary. There is no shared server to keep alive.

`init` defaults to `$HOME/.local/bin/grok`, `$HOME/.grok/config.toml`, and `$HOME/.config/grok-ca/redacted.invalid-chain.pem`. Override paths with `--binary`, `--config`, `--ca`, `--evidence-dir`, and `--redteam-root`, or `VERIFY_GROK_BIN`, `VERIFY_GROK_CONFIG`, `VERIFY_GROK_CA_BUNDLE`, `VERIFY_GROK_REDTEAM_ROOT`. A Linux/fleet agent supplies its own paths; no `/Users/redacted.invalid` path is required by the helpers. A zero-config host without explicit model rows uses `--baked`; Cargo/Rustup directories need not exist because no build is performed.

On this Mac the current runner/cases are in `/Users/redacted.invalid/Projects/upstream/wt/grok-build-responses/smoke/redteam`, **not** the code worktree. Discovery prefers that sibling when present, otherwise the checkout's `smoke/redteam`. An explicit root never falls back silently. The nine-case preflight reports missing cases, not success. `state.json` records the selected root and each ACP drive pins its `run.py` hash.

Isolation uses an owned `/tmp/verify-grok-*` root outside Git: separate `HOME`, `GROK_HOME`, cwd and TMPDIR. It pins `CARGO_HOME` and `RUSTUP_HOME` from the original environment/home **before** changing HOME (this Mac: `/Users/redacted.invalid/.cargo` and `/Users/redacted.invalid/.rustup`). No command here runs Cargo. `GROK_EXTRA_CA_BUNDLE` and `SSL_CERT_FILE` point to the private CA copy. Plugins, imported agents/hooks/rules/MCPs, memory, web tools and post-turn summaries are disabled; only the selected inert fixture is seeded. Initial title calls may still occur and are excluded from primary proof.

For the baked catalogue use a **new** run: `init --name baked --baked --fixture refprobe`. It removes `models_base_url`, `models_list_url`, model role/allow-list overrides and every semantic row override. Both `xai_api_base_url` and `cli_chat_proxy_base_url` point to unused loopback port 1; remote catalogue environment overrides are absent from the child allowlist. Only `base_url`/`env_key` row redirects remain. Inference still reaches the live proxy; it does not go to port 1.

## Doctor

Run `python3 -B "$VERIFY" doctor --run "$RUN"` before driving, and again whenever setup looks wrong. It records binary SHA/version, CA hash, immutable source-config hash, owned/non-operator homes outside Git, Cargo/Rustup homes, key **presence only**, and an authenticated GET of the proxy's `/v1/models`. PASS requires a nonempty model list, not merely TCP reachability. This is not a terminal-capability `grok doctor` substitute; it checks this inference instance. It writes only the verification receipt and makes no inference call.

## Drive

For the cold proof, drive [Gemini native code execution](features/gemini-code-execution.md):

```sh
python3 -B "$VERIFY" acp --run "$RUN" --journey gemini-code --max-posts 8 --timeout 180
python3 -B "$VERIFY" evidence --run "$RUN" --check gemini-code
python3 -B "$VERIFY" cleanup --run "$RUN"
python3 -B "$VERIFY" evidence --run "$RUN" --check gemini-code
```

The ACP helper imports the selected **existing `run.py` AcpSession**, initializes `grok agent stdio`, enters a real session, enables `/always-approve on` only in that owned session, and sends user prompts. It uses `session/set_model` for the Opus switch. It does not seed chat history or call internal setters. A POST cap counts **all** forwarded POSTs, including side calls; per-prompt deadlines and `--max-posts` bound a run. A timeout, missing prerequisite, unknown request role or missing terminal is failure, never zero-cost success.

Headless entry and same-cwd continuation use the actual `-m`, `-p` and `-c` path:

```sh
python3 -B "$VERIFY" headless --run "$RUN" --label seed --model gemini-3.8-flash \
  --prompt 'Remember VERIFY_GROK_HEADLESS_218 and reply with it. Do not use tools.' --expect VERIFY_GROK_HEADLESS_218
python3 -B "$VERIFY" headless --run "$RUN" --label continue --model gemini-3.8-flash --continue \
  --prompt 'Repeat the exact marker from the previous turn. Do not use tools.' --expect VERIFY_GROK_HEADLESS_218
```

These commands require a live, **not cleaned** run. To try this after the cold proof, initialize another unique name first. Underneath, the command is `grok -m MODEL -p PROMPT --no-subagents --disable-web-search --max-turns 6 --always-approve`, with `-c` on continuation. `--effort` adds the real `--reasoning-effort` flag. Evidence records argv, cwd, stdout/stderr, exit/timeout and the resulting session files.

Choose the matching feature recipe rather than running every journey. Messages reuse/interleave requires `--fixture fleet`; Responses and compaction use `--fixture refprobe`. Compaction requires the matching `--profile compaction-local` or `compaction-remote` at init. The remote profile retains the existing cap and refuses a below-20k cap; the local profile deliberately chooses 8192. A `models` drive and `baked-windows` ACP journey make no inference requests.

The regression adapter is explicit: `python3 -B "$VERIFY" redteam --run "$RUN"` checks the **exact nine-file roster** without live calls. Add `--execute --budget 80` only when that larger run is authorized. It reuses `run.py`, preserves prompts/assertions, and rebinds only cwd and the refprobe executable/args in memory for portability. No case in the external worktree is edited.

## Evidence

Proof lives in `$HOME/grok-verify-evidence/NAME` (or the selected evidence directory), outside Git. Each drive records its action/RPC transcript, effective **sanitized** config, process identity, request/response pairs and `evidence.json`. Session files and logs are written directly into that persistent evidence directory through owned symlinks. Never commit raw captures.

The recorder forwards original request-body bytes and native URL paths to the configured origin. It handles Responses `/v1/responses`, Messages `/v1/messages`, Chat Completions, and Gemini `/v1beta/models/MODEL:streamGenerateContent?alt=sse`. Gemini's model comes from the URL, **not `body.model`**. Request artifacts retain parsed body, raw-body hash/length, header **names** and noncredential request ID; response artifacts retain streaming bytes, raw-response hash/length, HTTP status, EOF and elapsed time. Credentials and auth-prefix fields are never evidence to quote. Redacted fidelity evidence fails the code/signature comparison instead of silently passing.

Use `evidence.json.primary_requests` in recorded order, with `actions.json` turn boundaries. It separately lists title, recap, dashboard, metadata and compaction requests. One user turn can contain several primary POSTs. Do not select `req-0001` as turn one, count every POST as an inference, or use a declaration/usage field alone as execution proof. Unknown POST roles fail visibly. Side-call status is preserved but never substitutes for primary success.

Require real returned results, HTTP 200 plus the wire's terminal marker, useful completed user turns, and the feature's observable state. Gemini proof additionally requires provider `executableCode` and `codeExecutionResult`, exact same-model replay including IDs/signatures, correct arithmetic, and their absence on the Opus wire. Search proof requires actual search response blocks and inert MCP execution. Compaction proof distinguishes an input `compaction_trigger` from local summary artifacts. The recorder observes **harness → deployed proxy**, not proxy → first-party provider.

Standalone offline extraction is also executable:

```sh
python3 -B "$SKILL/helpers/evidence.py" "$RUN/drives/gemini-code" --check gemini-code
```

## Cleanup

```sh
python3 -B "$VERIFY" cleanup --run "$RUN"
python3 -B "$VERIFY" evidence --run "$RUN" --check gemini-code
python3 -B "$VERIFY" sweep "$SKILL" "$RUN"
```

Cleanup verifies the owned marker and PID start identities, refuses an active unrelated helper, and removes only that run's temporary root. Each drive's `finally` already stops its own binary/process group and loopback server. No process-name kill, operator leader kill, Cargo cleanup, shared HOME deletion or Git cleanup is used. Cleanup is repeatable. The final receipt requires the temp root gone, proof directory still present, and unchanged source config/binary. Run cleanup after a failed attempt too; inspect/retain the failed evidence, then launch a new name. Never reuse a drive label or overwrite captures.

## Helpers

- `python3 -B "$VERIFY" --help` lists the control commands above. Entry scripts and fixtures are executable; Python is shown explicitly for consistent interpreter selection.
- `python3 -B "$SKILL/helpers/test_helpers.py"` runs only deterministic offline helper tests, not product tests or provider calls. `common.py` and `capture.py` are imported support modules, not additional launch commands.
- Init seeds either `python3 fixtures/refprobe_mcp.py` or `python3 fixtures/fleet_mcp.py` into the private MCP config using the resolved interpreter and copied fixture path. Both speak stdio JSON-RPC and have no external service mutations. The fleet fixture exposes 300 tools; refprobe retains the nested `$ref` schema. Invoking a fixture directly waits for JSON-RPC stdin; it is not a network server.
- `sweep` scans case-insensitive `sk[-_]` tokens with 16+ trailing characters, JWTs, long Bearer tokens and literal credentials. The mandatory proxy key plus non-path secret-named environment values are loaded through a **0600 pattern file**, never argv; the pattern file is removed afterward. It fails on an unset proxy key or a hit, and reports paths/counts only. Do not quote raw logs before this check.

Use `/maintain-verification-skill` (`/pstack:maintain-verification-skill` in Claude Code) to keep the feature map and these commands aligned with future app changes. The [proof record](PROOF.md) distinguishes fresh helper proof from inherited feature receipts and unrun surfaces.
