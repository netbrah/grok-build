---
name: verify-grok
description: Drive an installed grok CLI/ACP binary through an explicit environment profile, capture primary wire requests and prove features. Use /verify-grok for live proxy verification; the first-party profile has one verified gpt-6.1-sol marker and still needs a separate proof for every other direct-provider check.
---

# Verify Grok

Read [the feature index](features/README.md) and choose an **environment profile** before driving the installed binary. Never build, install, push, edit the operator config, or send hand-built inference requests as a substitute for the real CLI/ACP path. Live inference spends credit; one successful profile is not evidence for another.

## Environment profiles

- [proxy-redacted.invalid](profiles/proxy-redacted.invalid/README.md): **VERIFIED-LIVE**, APEX/proxy environment. All live receipts produced on the origin Mac belong to this profile.
- [first-party](profiles/first-party/README.md): **VERIFIED** for one headless `gpt-6.1-sol` marker on the no-proxy M4 Max. Other first-party features stay unverified. The profile has direct provider rows, no extra CA and a hard two-POST budget per feature. `gpt-4.1-mini` is not an eligible row.

Profile files are the sole home of machine-specific paths, hosts, credential-variable names, model rows/roles, binary pins, catalogue endpoints, case locations and budgets. `profile --shell` exports only public path/model variables; it never exports credential values. A selected profile never silently falls back to another environment or the normal xAI lane.

## Launch

Prerequisites: Python 3.11+, an installed binary, a baseline read-only config and the credentials/trust setup declared by the selected profile. From this project skill, or an explicitly selected published skill directory:

```sh
SKILL="$(git rev-parse --show-toplevel)/.grok/skills/verify-grok"
VERIFY="$SKILL/helpers/verify_grok.py"
PROFILE=proxy-redacted.invalid
python3 -B "$VERIFY" profile --profile "$PROFILE"
eval "$(python3 -B "$VERIFY" profile --profile "$PROFILE" --shell)"
NAME="verify-$(date -u +%Y%m%dT%H%M%SZ)"
RUN="$VERIFY_EVIDENCE_ROOT/$NAME"
python3 -B "$VERIFY" init --profile "$PROFILE" --name "$NAME" --fixture refprobe
python3 -B "$VERIFY" doctor --run "$RUN"
```

For a published copy, set `SKILL` to its actual directory; helpers do not infer an app worktree from the skill location. The profile supplies the code/catalogue/case paths. Explicit `--binary`, `--config`, `--ca`, `--redteam-root`, `--temp-parent` and `--evidence-dir` overrides are available; unresolved template paths fail visibly.

`READY` means the owned temp HOME/GROK_HOME/cwd, sanitized config and chosen inert fixture exist outside Git. Doctor PASS makes it worth driving. Profiles with a CA copy it privately and export the two extra-trust variables; the first-party template copies no CA and exports neither. Cargo/Rustup homes are pinned separately before HOME changes, but no Cargo command is run. Plugins/imported agents/hooks/rules/MCPs, memory, web tools and post-turn summaries are disabled. Initial title calls may still occur.

The first-party template seeds only its direct rows, not proxy or normal xAI rows from the baseline config. Its initial adapted-host proof needs explicit `init --allow-unverified`; that acknowledgment does not raise its budget or turn proxy evidence into first-party verification. Use `doctor --offline` for local key-presence/identity checks without provider access. Do not activate that template live on the origin Mac.

Baked catalogue and full compaction scenarios require the proxy profile. `--baked` removes remote catalogue/semantic row overrides and uses the profile's disabled catalogue endpoints. `--scenario compaction-local` selects the capped local path; `--scenario compaction-remote` retains the existing supported cap. `--profile` always names an environment, never a compaction engine.

## Doctor

`python3 -B "$VERIFY" doctor --run "$RUN"` records actual binary SHA/version, immutable config hash, owned/non-operator homes outside Git, pinned toolchain homes and credential **presence only**. Its live metadata GETs and header schemes come from the profile. Require nonempty model lists/200, not merely TCP reachability. `doctor --offline` makes no provider request and returns `OFFLINE-PASS`; this never marks the first-party template verified. No credential value is printed.

## Drive

Start with one cheap user-path marker, not a full proxy battery:

```sh
python3 -B "$VERIFY" headless --run "$RUN" --label seed --model "$SMOKE_MODEL" \
  --max-turns 1 --max-posts 2 --prompt 'Remember VERIFY_GROK_HEADLESS_218 and reply with it. Do not use tools.' \
  --expect VERIFY_GROK_HEADLESS_218
python3 -B "$VERIFY" evidence --run "$RUN"
```

Underneath this is the real `grok -m MODEL -p PROMPT` path with no-subagent/web flags, recorded stdout/stderr, exit/timeout and state. A continuation adds `-c` in the same private cwd/home. The [model-switch light variant](features/model-switch.md) uses one new cheap recall call from an already completed baseline; do not conceal extra seeds/titles in a feature budget.

For the **proxy** three-turn proof use `python3 -B "$VERIFY" acp --run "$RUN" --journey gemini-code --model "$GEMINI_MODEL" --to-model "$SWITCH_TO_MODEL" --max-posts 8`, then `evidence --check gemini-code`. ACP imports the profile's existing `run.py` client, initializes the real stdio agent/session and sends user prompts. It uses real slash commands/model switching, never seeded history or internal setters. Missing runner/capability/profile support is failure.

Every forwarded POST counts, including title/recap/dashboard/retry calls. First-party caps cannot exceed two and its cheap defaults have one agent turn; the helper refuses larger requests before execution. Proxy native-search/compaction recipes use only their separately authorized budgets. A timeout, exhausted cap, unknown POST role or missing terminal is incomplete proof, not a retry invitation.

The proxy `redteam` command preflights the profile's exact case roster without live calls. `--execute` uses that profile's regression authorization; the first-party template refuses it. The adapter preserves assertions/prompts and changes only owned cwd/fixture paths in memory.

## Evidence

Evidence lives at `$RUN`, outside Git, and survives cleanup. Each drive records actions/RPCs, effective sanitized config, process identity, request/response pairs and `evidence.json`; `environment.json` and state pin the selected profile file/hash and actual paths/models. Session/log directories write directly to the persistent proof folder through owned links. Never commit raw captures.

The recorder prefixes local URLs by original origin and removes that routing prefix before forwarding. It does not rewrite request-body bytes or native API paths; auth must belong to that origin. This keeps two direct providers and proxy routes separate without sending one profile's key to another host. Gemini derives its model from the URL, not `body.model`. Artifacts retain parsed body, raw hashes/lengths, header **names**, noncredential IDs, complete streamed response bytes/status/EOF/time; never quote credential/auth-prefix values.

Use the primary index with actual user-turn boundaries. Metadata, titles, recap, dashboard and compaction remain separate; one turn can have several primary POSTs. Do not use the first numbered request, declarations or usage alone as execution proof. Require returned results/state, complete 200 streams and the mapped observable outcome. Native code additionally requires successful provider execution, exact part/ID/signature replay and a clean switched wire. Redacted fidelity evidence fails instead of masking differences.

Proxy captures observe harness → configured proxy, not first-party delivery. The recorded first-party delivery is the `gpt-6.1-sol` headless marker; other direct-provider paths stay unverified until their own adapted target runs. Standalone offline extraction is `python3 -B "$SKILL/helpers/evidence.py" "$RUN/drives/LABEL" --check CHECK`.

## Cleanup

```sh
python3 -B "$VERIFY" cleanup --run "$RUN"
python3 -B "$VERIFY" evidence --run "$RUN"
python3 -B "$VERIFY" sweep --profile "$PROFILE" "$SKILL" "$RUN"
```

Cleanup checks ownership markers/PID starts, refuses a concurrently active unrelated helper and removes only this run's temp root. Drives already stop their own process group/server in `finally`. No process-name/leader kill, Cargo cleanup, shared-home deletion or Git cleanup is used. Require removed temp state, surviving proof and unchanged source config/binary. Clean failed attempts too, retain their evidence and use new names/labels.

## Helpers

- `python3 -B "$VERIFY" --help` lists controls; `profile --profile "$PROFILE" --shell` exports public variables safely. Main/evidence/tests and fixtures are executable. Imported `common.py`, `capture.py` and `profiles.py` are support modules, not extra launch commands.
- `python3 -B "$SKILL/helpers/test_helpers.py"` runs deterministic offline helper/profile tests, no provider calls or product builds.
- Init copies the selected `refprobe_mcp.py` or `fleet_mcp.py` and interpreter into private stdio MCP settings. Both have no external service mutations; the fleet has 300 tools and refprobe preserves its nested `$ref` schema.
- `sweep --profile "$PROFILE"` checks case-insensitive sk/JWT/long-Bearer shapes and literal required-profile/all-environment secrets via a removed **0600 pattern file**, never argv. Unset required keys or hits fail; only names/counts/paths are reported.

Use `/maintain-verification-skill` (`/pstack:maintain-verification-skill` in Claude Code) to keep profiles and the feature map honest as the app changes. [PROOF.md](PROOF.md) states exactly which profile/path ran and what remains unverified.
