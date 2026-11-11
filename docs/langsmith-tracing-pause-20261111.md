# Apex trace-emission pause — 2026-11-11

**Tracing remains disabled pending an explicit review decision.** This is a source/deployment record, not approval to resume telemetry or launch experiments. The machine-readable record is [`deploy/apexai/releases/20261111-tracing-pause.json`](../deploy/apexai/releases/20261111-tracing-pause.json).

## Current controls

| Producer | Persistent control and verified outcome |
| --- | --- |
| New native fleet launches | Launcher forces `LANGSMITH_TRACING=false` and `OTEL_TRACES_EXPORTER=none` after credential decoding and before hook/native startup. |
| Readable hooks in configured sessions | Shared handler forces tracing false, drains stdin and returns success without executing its engine. |
| Mastra Search | Production overlay sets `OBSERVABILITY_ENABLED=false` and clears `otelExternal.endpoint`; all three new pods verified exporter initialization disabled. |
| Clangd and Pyrefly | Both production charts set `otel.enabled=false` and emit `OTEL_SDK_DISABLED=true`; all four new pods verified disabled before client/exporter/provider construction. |
| Already-running native sessions and detached senders | Operator revoked the old shared tracing personal token. At 19:59:23 UTC both a project read and a zero-span OTLP request using that token returned HTTP 403. Older processes may still attempt uploads, but that credential no longer authorizes ingestion. |

No model/tool credentials, service images, storage, MCP functionality, user profiles or the deployed native binary were changed by this pause. No new tracing token was created. The rotated admin key is for authorized administrative reads only and was not deployed into exporter configuration.

The shared source pause was committed as **`088a496e6dd52bd8a02018104bdaa8c9bb592a65`**, normal-pushed to Bitbucket, and atomically published at **19:40:04 UTC**. Backups remain at `/x/eng/apex/apexai/archive/20261111T194004Z-trace-pause-ctuqqoza`.

- Live launcher SHA-256: `672b10dc8fd0f0aecfa9eb1635204ae96ecc1bca52c7496b00fbf139a83af387`.
- Live readable handler SHA-256: `1aad3941359d7864a6076c1f69aa365c02a55747c8bbf08efcf490ac190044c4`.
- Four permanent offline pause-contract tests passed; they invoke fixture scripts only and create no traces or model calls.

## MCP GitOps changes

| Stack | Merged Bitbucket source | PR | Final verified state |
| --- | --- | --- | --- |
| `mastra-search-stack` | `13b7a250a0d37e490822ad3ecdbc67d7c10e2023` | [211](https://bitbucket.ngage.redacted.invalid.com/projects/APEX/repos/mastra-search-stack/pull-requests/211) | Both Argo applications Synced/Healthy; 3/3 Ready/Serving, no active old pods. |
| `clangd-oracle-stack` | `624e906d73ad9a477a1f5e1685c96821aafc0719` | [2](https://bitbucket.ngage.redacted.invalid.com/projects/APEX/repos/clangd-oracle-stack/pull-requests/2) | Deployment synced/Healthy; 2/2 Ready, no active old pods. |
| `pyrefly-oracle-stack` | `2c7fec9b26da82acc5569ebe4729d54576d3d203` | [120](https://bitbucket.ngage.redacted.invalid.com/projects/APEX/repos/pyrefly-oracle-stack/pull-requests/120) | Synced/Healthy; 2/2 Ready, no active old pods. |

All seven PID 1 environment checks verified disabled initialization and absent exporter endpoint/header variables. These changes used tracked chart/config source and normal Bitbucket PR merges, not direct live Deployment or untracked Helm edits.

Caveats are preserved: Clangd's unused SOMAP PV/PVC remains intentionally OutOfSync; its serving Deployment is synced. Mastra post-merge Jenkins master build 222 failed; investigation returned HTTP 403, so the cause is unverified. Local chart lint/render invariants and actual exporter-disable checks passed, but unavailable Helm-unit/schema tooling does not establish a complete CI pass.

## Active-session containment

A project-scoped `monthly_traces=1` limit was created and read back with HTTP 200 at 19:43:42 UTC, limit ID `0a297342-55ad-4bb0-b7cd-323af120c8a1`. It was not an effective native OTLP stop on this deployment: the 19:50 UTC metadata check still counted 8,157 roots starting in the preceding minute. The private instance reported version **0.16.54**. Newer vendor documentation describes OTLP limit enforcement, but that does not establish this server's behavior.

The token revocation, rather than the cap, supplied the verified active-sender backstop. No assistant revocation occurred: an attempted metadata lookup stopped before any DELETE after the operator had already revoked the token. The later confirmation sent an empty OTLP body containing **zero spans** and was rejected with 403.

The created cap remains documented for a future explicit rollback. It must not silently be removed or treated as proof that old processes stopped making requests.

## Preserved source and binary identity

- Linux shipping branch: **`apex-1r8-apexai-fleet-hydration`**, Bitbucket `apex/grok-build`.
- Canonical and approved build roots are independent clones at `/x/eng/ai_engineering/APEX/grok-build` and `/x/eng/apex/build/apexai-src-1f23dac8`.
- Deployed native remains source **`2608af2eaf4d742ac60d5f3a71dd00114e0ccc90`**, SHA-256 **`719e421985848410d2dfff1d7fdc49cb3858470245f033f1b490a86e6071fc54`**.
- Selective reduction source **`8030f1e14edda524866c41ae5bc436ee39cab4fd`** is pushed and built, but **not deployed or enabled**. It removes only explicitly clean standalone status-command roots and preserves other native tracing.
- Frozen candidate: `/x/eng/apex/build/apexai-releases/20261111T202044Z-langsmith-status-8030f1e14edd-lp5kkhuu/apexai`, SHA-256 **`b20db0630f0065b6f9e5e5be5976d683899793f2e5f4c38cb166914fa277862b`**.
- Candidate provenance SHA-256: `3acfbfaae443a19ee6579d8c3b32b1a2dd310c8e11c232e1ddd9e0ae8796823f`. Rust/Cargo 1.94.1, locked offline release with `xai-grok-shell/apex-deploy`, GLIBC 2.34, no RPATH/RUNPATH and resolved shared libraries.
- Candidate tests: 51 OpenTelemetry tests and 13 command-runner tests passed. The full pager/workspace suite was not run.
- Hook engine and passive memory release selectors remain unchanged. No dirty detached experiment, generated binary or credential material was staged into source control.

A later source/documentation tip does not change the compiled candidate's `8030f1e1` identity or the deployed binary's `2608af2e` identity.

## Re-enablement gates

1. Explicit operator decision on the useful trace policy, privacy, retention and budget.
2. New dedicated tracing credential; keep administrative read credentials separate and never copy them into fleet DAT/exporter configuration casually.
3. Remove the specific created project cap only after reviewing its original state and server behavior.
4. Reviewed source changes to restore launch/hook emission, plus coordinated GitOps service changes. A newly minted key alone must not resume tracing.
5. Controlled small canary with actual root counts, truthful parent IDs, negative-call/error checks, token/cost fidelity and a hard stop before broad deployment.
6. Confirm collection limits on the actual deployed server, rather than assuming newer documentation applies. Measure a completed billing window and distinguish roots, child spans, retention upgrades and model/evaluator usage.

Administrative REST reads and statistics queries do not create trace records. Model-assisted analysis, evaluators, Playground calls and retention-extension actions can produce separate costs. Avoid all such live experiments during the pause.

## Internal preparation

The read-only Opus `langsmith-meeting-research` workflow produced an investigation, independent verification and meeting brief. Its relative-path/current-source gaps and stale observations remain explicitly unresolved until reconciled against absolute source roots and the safe baseline receipt. The follow-on `langsmith-postmortem` workflow prepares a private internal response pack; it is not authority to contact leadership or a vendor.

Private financial discussion, user prompts, raw traces, credentials and internal response drafts stay outside Git. No outreach or refund request was sent.
