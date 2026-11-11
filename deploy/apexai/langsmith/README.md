# Fleet LangSmith hooks for Grok

**Trace emission is paused as of 2026-11-11.** The fleet launcher forces `LANGSMITH_TRACING=false` and `OTEL_TRACES_EXPORTER=none`; the shared readable hook drains input and returns success without invoking its engine. A supplied key does not override this pause. The old shared tracing token was revoked by the operator and verified rejected by the private OTLP endpoint. Re-enabling requires explicit approval, a new tracing credential and coordinated source/config changes. See [`../releases/20261111-tracing-pause.json`](../releases/20261111-tracing-pause.json).

The installed integration below remains preserved for a future controlled resume. Users need no Node, Bun, package, hook or personal-config installation. Other exporter authentication guards remain intact.

## Runtime and destination

- The release contains a standalone **Bun 1.3.2 Linux x64 baseline** executable. It requires normal Linux system libraries, not a JavaScript runtime installation. Its GLIBC requirement is below the existing fleet harness binary's requirement.
- The immutable shared release is `/x/eng/apex/fleet/extensions/langsmith-grok/releases/<version>`; `current` selects the release for new launches.
- Each launch checks the release manifest and copies the executable and handler into `/var/tmp/apex-langsmith-grok-${UID}/releases/<version>`. These are real private copies, not mutable shared-file symlinks. Directories are owner-only; executable files must have the expected digest, owner, mode, and single-link metadata. Damaged copies are replaced atomically with fresh verified files. Unsafe directories or links are preserved and a fresh private location is selected instead. Code and state stay host-local rather than on NFS home directories.
- A private release receipt and last-good record allow a previously verified copy to run when the shared selection, manifest, or source is temporarily unavailable. Records are strictly parsed without evaluating shell text. Recovery requires at least one intact trusted source or previously verified private copy.
- `managed_config.toml` adds command hooks for all 15 canonical events. Personal configuration and unrelated hooks, passive Cognee memory, language servers, and all 19 fleet MCP definitions are preserved. The reserved `~/.apexai/hooks/cognee.json` manifest is copied privately and repaired at launch without following symlink targets. Legacy Cognee MCP names and manual memory skills are excluded separately.
- Uploads are pinned to **`https://langsmith.ai.eng.redacted.invalid.com/api/v1`**, project **`ApeXAI`**. The exporter authenticates with `LANGSMITH_API_KEY`; it has no public destination or replicas. Redirects and requests outside the private API are rejected.
- The hook exporter sends `Langsmith-Agent-Id: apexai` and `Langsmith-Agent-Environment: scs`. This does not change native OpenTelemetry headers.
- Credentials remain in process memory. Capture files contain redacted content, never exporter configuration or the API key. Redaction covers known credential environment values, credential fields, and the shared engine's secret patterns; it is not a guarantee that every secret in arbitrary source text can be recognized. Prompt, final-answer, and tool content are intentionally sent to the private project.

The launcher sets `APEXAI_LANGSMITH_BIN`, `APEXAI_LANGSMITH_HOOK`, `APEXAI_LANGSMITH_ROOT`, and `APEXAI_LANGSMITH_ACTIVE` for its child process. Their defaults require no user configuration. `APEXAI_LANGSMITH_EXTENSION_ROOT` and `APEXAI_LANGSMITH_LOCAL_ROOT` are test overrides.

## Trace contents and fidelity

Each prompt becomes an `APEXAI` chain with readable inputs and final outputs. Tools retain their actual names and tool-call IDs. Subagent chains retain their true session IDs and nest under the initiating parent prompt; named agent reuse receives a new prompt run, not a fabricated new child identity. Owned durable `SubagentSpawned` records supply the parent prompt and execution attempt, including when fresh subagent summaries omit ancestry. The background worker reconciles start records after Grok returns from its hook and persists them. Owned native subagent metadata identifies the expected execution attempt, preventing a prior wake from satisfying that work. Private reverse lookup retains bounded spawn-time bindings, and child hooks briefly retry asynchronous start publication; continuation prompts may share a proven attempt. Missing authoritative parent links are explicitly marked unresolved rather than inferred from ordinary forks. Compaction and lifecycle observations are recorded explicitly.

Managed events are:

```
SessionStart       UserPromptSubmit   PreToolUse
PostToolUse        PostToolUseFailure PermissionDenied
Stop               StopFailure       StopCancelled
Notification       SubagentStart     SubagentStop
PreCompact         PostCompact       SessionEnd
```

`SubagentEnd` is accepted as an alias but is not registered a second time. Stop and SubagentStop are repeatable gates. They do not establish completion. Their provisional assistant text remains on the hook observation; root output updates wait for durable completion because the private batch API requires an end time on patches. A detached worker waits briefly for the transcript flush and finalizes only from the owning prompt's durable `TurnCompleted` record. Missing terminal tool or compaction records are marked unresolved, not successful. Cached finalization repairs closure state after interrupted publication.

An owning prompt's durable `ResponseCompleted` record can establish an LLM child only when it contains the actual model, measured elapsed milliseconds, enqueue timestamp, and native `{session_id}-{counter}` event ID. Missing or conflicting evidence is omitted rather than inferred from streamed messages or the final model setting. Replayed chunk and response IDs are deduplicated; conflicting or truncated output is marked partial. Provider request inputs are not recorded and are explicitly marked unavailable. The run interval is reconstructed from the native elapsed measurement and enqueue timestamp; it is not an observed provider start/end interval.

Per-response usage restores cached input tokens to the full input count and includes reasoning tokens once within output. Only positive, safely representable native reported USD ticks become cost; absent, zero, invalid, or unreported values remain unknown, not free or estimated from model prices. Unreported input/output cost components remain null. Prompt usage, including subagents and incompleteness markers, stays aggregate metadata and is not indexed again as model-call usage. Keep native tracing for the additional event detail. Older harness records without the new response evidence continue to produce readable prompt and tool traces without invented LLM children.

## Failure handling and limits

Hooks capture to private host-local files and wake a detached copy of the executable. Network delivery is outside the synchronous hook path. The copied handler runs the engine with an independent three-second deadline and a half-second kill grace, retaining its timeout leader until same-group descendants exit. Intentional detached upload workers are preserved. A separate four-second managed-command deadline retains its own verified process-group leader, protecting a missing or changed handler and its same-group descendants without competing with the engine's earlier deadline. Both paths suppress stdout/stderr, drain remaining input, and return success. The native hook deadline remains five seconds.

Optional hydration runs in an isolated subprocess with a ten-second deadline. Only a complete, explicitly allowed environment handoff activates the hooks. Missing or malformed bootstrap code, failed hydration, and inherited activation cannot terminate or replace the harness. Native tracing is unaffected when hooks are disabled or unavailable.

- Hook input: at most 2 MiB; individual content strings: 128 KiB; content arrays: 2,048 items, with omission markers.
- Transcript reconstruction: at most the last 32 MiB, with truncation metadata; incomplete JSONL cannot establish completion.
- Adapter state: at most 16 MiB. Ordinarily the latest 16 closed turns are retained; more closed history may be evicted for the byte budget. Open turns are never silently evicted, and an oversized update leaves the previous readable state intact. Turn numbering remains monotonic.
- The shared engine's existing delivery bounds are **500 queued captures and six hours of source age**. Delivery after longer outages or unusually large individual turns is not guaranteed.
- Subagent reverse lookup: at most 32 execution bindings and 1 MiB per child; older bindings may be evicted for the byte budget. Child linkage waits at most 750 ms for asynchronous publication before marking unavailable ancestry unresolved.
- Inactive hook state, subagent lookup, finalization caches, and status receipts expire after seven days during launch recovery. Pending delivery is never removed by this hook-level cleanup. Unexpected files, links, permissive paths, and busy writers are skipped or rejected.
- Successful launch-recovery scheduling is recorded at most once every ten minutes per user and host under a private nonblocking lock. Future-dated or unsafe stamps do not suppress recovery, and failed scheduling is not stamped. Scheduling has a two-second deadline and one-second kill grace; worker lifetime is also bounded. Subsequent hooks and launches recover saved work after a failed wake or temporary delivery failure.
- Old copied releases are retained because an already-running harness can still reference them. Operators may remove an obsolete copy only after the associated sessions have exited.
- A changed destination credential has a distinct storage identity; a worker cannot deliver saved content using mismatched credentials.

Disable only the new hooks for a launch with `APEXAI_LANGSMITH_HOOKS=0`. `LANGSMITH_TRACING=false` also disables them. Neither switch removes or rewrites personal settings.

## Preserved native status-line reduction candidate

Source `8030f1e14edda524866c41ae5bc436ee39cab4fd` is tested, built and frozen but is **not the deployed native binary**. The global pause above takes precedence; the diagnostic override below cannot re-enable it. In that candidate, private native export omits only `status_line.command_run` roots with one explicit Boolean `success=true`, no recorded error, no parent, and no events, links, or dropped diagnostics. The producer marks success only for a clean subprocess exit. Nonzero exits with printed output and capped output keep painting their existing rows, but their diagnostic traces are retained with bounded `error_kind` and OpenTelemetry error status. Missing or ambiguous success markers are retained.

This removes repeated successful display-refresh traces without changing command execution, refresh cadence, aggregate status-line health, or readable hooks. All other native session, model, tool, response, timing and correlation spans remain unchanged. Raw SSE chunk logs are already excluded through `sampling_log=off`.

Set `APEXAI_LANGSMITH_STATUS_COMMAND_TRACES=all` before a short diagnostic launch to restore successful status-command traces. Other values keep the reduced policy. The setting is read once when the private exporter is constructed, so already-running processes retain their existing policy and binary. The reduction applies only to private LangSmith; other exporter authentication and session-metrics guards remain unchanged. `LANGSMITH_TRACING=false` disables both private native export and the readable hooks, while `APEXAI_LANGSMITH_HOOKS=0` disables only the readable hooks. Neither is needed for this targeted reduction.

LangSmith bills root traces with their children counted as one unit. Dropping a child timing span alone is not a demonstrated reduction in billable traces. Use project-level root counts and the granular-usage API to verify results, and distinguish measured counts from estimates during rollout.

## Build and test

Build on the fleet build host with Node 22 and pnpm; developer machines need neither tool:

```bash
cd deploy/apexai/langsmith/engine
pnpm install --frozen-lockfile --ignore-scripts --registry=https://npm.repo.eng.redacted.invalid.com/
pnpm check
pnpm test
pnpm build
cd ../../../..
python3.11 deploy/apexai/tests/langsmith_test.py
python3.11 deploy/apexai/tests/langsmith_hydrator_test.py
python3.11 deploy/apexai/tests/optional_hooks_test.py
python3.11 deploy/apexai/tests/cognee_test.py
python3.11 deploy/apexai/tests/cognee_hooks_copy_test.py
bash deploy/apexai/tests/launcher_test.sh
bash deploy/apexai/tests/config_test.sh
python3 deploy/apexai/tests/home_compat_test.py
```

`dist/` is a build artifact, not committed source. `SHA256SUMS` and `build-provenance.json` identify the compiled binary, bundle, handler, licenses, source commit, compiler, and supplied archive. Commit the scoped source before the final release build so the provenance names the actual source commit. Rebuild from the same approved worktree.

The engine is vendored from `@langchain/plugins-base` 0.6.2 at upstream commit `d55ede3ed4d01b9ad6a8a3f20c4f405374a5b18f`. Its MIT license and original file digests are retained. The only vendor code changes extend the integration metadata contract with `grok`. Bun's pinned upstream runtime license notice and dependency notices accompany the release. The bundled JavaScript is included so it can be recompiled with a modified Bun runtime using `bun build --compile --target=bun-linux-x64-baseline --define LS_COMPILED_BINARY=true hook-engine.mjs`.

## Publish, verify, and roll back

1. Back up the live launcher and managed configuration, preserving their modes. Record the current native binary digest and current hook release, if any.
2. Copy the complete checksummed `dist/` artifact into a new, uniquely named shared release. Verify every digest. Make the release read-only; never overwrite an existing release.
3. Install the matching `langsmith.sh` and `hook.sh` beside the fleet launcher. Add only the source commit's hook stanzas to the current managed configuration, preserving every existing fleet section and hook. Verify the resulting configuration with the harness parser. Atomically select the new `current` symlink and replace the configuration and matching launcher. The inactive fallback handler makes configuration-first activation safe.
4. Run a fresh headless harness as `svc-apex` in a controlled workspace. Verify private copied files, no installed Node/Bun requirement, readable root/tool traces, final completion, subagent nesting, and unchanged native binary and exporter settings. Query only controlled trace IDs; never dump decoded credentials or raw production traces.

For immediate rollback, restore the backed-up launcher and managed configuration atomically. New launches then use the previous behavior. If only the hook release is being rolled back, atomically point `current` at the previous immutable release. Retain the new release and private copies until its running sessions have exited. The native harness binary and native OpenTelemetry environment do not need to be changed.
