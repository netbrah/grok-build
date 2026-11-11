# Apex LangSmith usage reduction

Audit date: **2026-11-11 UTC**. Internal preparation for a possible discussion on **Friday, 2026-11-13**.

**Later operator decision:** pause all Apex trace emission until review. The tested selective reduction is preserved as an undeployed candidate, not enabled production policy. Launch/hook controls, merged MCP GitOps changes and rejected old-token ingestion are documented in [the trace-pause guide](langsmith-tracing-pause-20261111.md). Nothing in this proposal authorizes resuming tracing or sending external communications.

## Recommendation for a future controlled resume

Remove repeated successful status-line command roots from private LangSmith export before sampling useful engineering activity. Keep native session, model, tool, response, timing, usage, cost and correlation evidence; keep the readable hook integration and MCP service exporters.

The dominant measured source is `status_line.command_run`, a display-refresh measurement, rather than one trace for every raw server-sent event (SSE) chunk. The native provider already excludes the `sampling_log` target containing those chunk logs. Post-stream Agent Client Protocol notifications can still create `acp_dispatch` roots; these are a separate, much smaller source in the measured sample and remain enabled.

LangSmith's saved official [usage documentation](https://docs.langchain.com/langsmith/view-usage) says one root run and its child spans count as one billable trace. Removing child timing spans alone is therefore not demonstrated contract reduction. This change removes complete, locally verified leaf roots and does not rewrite parents or trace IDs.

## Measured baseline

Project: **ApeXAI**, private LangSmith instance. Run-statistics window: **2026-11-10 00:00:00 UTC through 2026-11-11 00:00:00 UTC**.

| Metric | Count |
| --- | ---: |
| Root runs | 9,060,499 |
| All runs, including child spans | 10,395,739 |
| `status_line.command_run` roots | 8,635,697 |
| Other root runs | 424,802 |
| Status-command share of roots | 95.3% |

The same-window recent-hour query, 2026-11-11 16:48:11–17:48:11 UTC, counted **162,486 roots**, including **154,896 status-command roots**.

The separate granular billable-usage API returned **9,028,084 ApeXAI traces** and **9,032,468 traces across all API-visible projects in two visible workspaces** for its returned bucket, **2026-11-10T05:00:00+00:00**. That API measures insertion time. Its returned bucket boundary differs from the requested UTC run-statistics window; these values are not interchangeable and do not establish the entire organization or contract scope.

The corporate message reports **approximately 4.5 million traces/day against a 4 million contract limit**. Those are reported figures, not verified contract terms. The newer project readings differ; confirm the dates, time zone, workspace coverage, root-trace definition and daily-versus-billing-period interpretation with Allen He before presenting an organization-wide total.

Older status-command spans contain only elapsed time, not a success marker. Their recorded zero error rate does **not** prove that every command exited cleanly. The 95.3% source share is a reduction opportunity, not a claim that 95.3% has already been saved. The 424,802 other roots are a historical remainder, not a post-rollout forecast; retained status failures and older active processes will add to it.

## Exact policy

The private exporter omits a span only when all of these hold:

- Its instrumentation scope is `grok-cli`, its exact name is `status_line.command_run`, and it is an unparented local root.
- It has exactly one Boolean `success=true` attribute.
- It has no error status, error kind, events, links, or dropped diagnostics.

The producer records clean success only for a zero-exit command with no observed I/O or process-group enrollment diagnostic. Nonzero exits that printed output and output-limit cases still paint their existing output, but remain traceable. Timeouts, failed launches, read/write failures, interrupted runs, missing markers, duplicate or malformed markers, parented spans and unknown span types remain traceable.

The stderr diagnostic latch survives cancellation between a failed first read and a pending drain. A deterministic regression invokes the real drain helper with an error-then-pending reader and verifies that a zero exit retains the error classification. Command execution, timing bounds, refresh cadence and existing aggregate health counters remain unchanged.

All other native spans pass through the existing redaction and identity enrichment. The sampler, global OpenTelemetry filter, W3C propagation, native authentication checks for other destinations, readable hook engine, managed hooks and MCP deployments are unchanged.

`APEXAI_LANGSMITH_STATUS_COMMAND_TRACES=all` restores successful command traces for a short diagnostic launch. The flag is read once at exporter creation; it does not disable or sample other tracing. `LANGSMITH_TRACING=false` would disable both private native export and readable hooks and is not this policy. A private exporter authenticated by `LANGSMITH_API_KEY` is independent of the native session-metrics credential gate.

## Engineering use cases retained

| Data source | Purpose |
| --- | --- |
| Readable prompt, tool, subagent and durable response hooks | Inspect problem-solving steps and final results; select ONTAP cases for evaluation; preserve actual per-response model, token and reported cost evidence. |
| Native request, stream, tool, session and response spans | Diagnose latency, retries, provider errors and tool behavior; retain timing detail and native identifiers. |
| Mastra Search, Clangd and Pyrefly service traces | Inspect search/language-server requests and service latency; identify service failures independently of the harness. |

Correlation uses actual session, prompt, request and tool identifiers and propagated context when available. This does not claim that every readable/native/service run already shares one complete tree. Earlier controlled evidence established one native/readable/Mastra correlation; the separately verified Rust services still have documented incoming-parent and error-classification gaps. Those remain follow-up work rather than reasons to remove useful traces.

Unreported model cost remains unknown, not zero. This reduction does not repair or replace the separate footer cost display.

## Validation and rollout status

The private OpenTelemetry crate's **51 tests passed** on the final exporter policy, covering header isolation, private authentication, redaction, identity metadata, context propagation, malformed markers, diagnostic retention, mixed batches, empty batches without HTTP, and the explicit override.

The final command-runner release suite also passed: **13 tests**, including real subprocess output, nonzero exits, stdout/stderr limits, whole-process-group teardown, timeout handling, typed producer fields, zero-exit diagnostic retention, and error-then-pending drain cancellation. Both suites used Rust/Cargo 1.94.1 with locked offline release builds. This is 64 passed tests, not the complete 9,703-test pager library or the entire Rust workspace. Final source review closed both diagnostic-retention findings with no remaining findings.

The fleet binary remains unchanged because the later full pause superseded enabling the reduction. Candidate source `8030f1e14edda524866c41ae5bc436ee39cab4fd` was built and frozen as `grok 1.0.24 (8030f1e14edd)`, SHA-256 `b20db0630f0065b6f9e5e5be5976d683899793f2e5f4c38cb166914fa277862b`; it is not selected or emitting production traces. Its release and provenance are in the current pause record. Initial canaries with incomplete launch authentication stayed on the login/welcome screen and did not exercise the status command. A corrected baseline supplied the existing fleet model credential, invoked the command 12 times and read 11 stored private roots with HTTP 200; its one-shot diagnostic row was not observed, so that canary remains incomplete rather than being reported as a full pass.

Existing sessions keep their already-running binary and exporter policy. An atomic shared binary update applies to new launches without per-user configuration changes; it cannot retroactively remove already-ingested traces or immediately change older processes. Keep previous immutable binaries for rollback and active sessions, and measure a complete subsequent billing window after adoption.

## Friday discussion

1. Confirm the billed unit, contract window, time zone and organizational scope against the quoted 4.5M/4M figures.
2. Present this measured status-line source breakdown and the tested, destination-scoped reduction.
3. Review the retained data and use cases above with representative private traces, without exporting user prompts or credentials into source-control reports.
4. Compare post-rollout project and organization root counts before deciding whether real engineering sessions need sampling or a larger contract.
5. Keep evaluation datasets and experiments bounded and separately attributed; expand analysis of the historical ONTAP case studies after the evaluator and correlation prerequisites are proven.

Baseline receipt: `/u/redacted.invalid/.apexai/operations/langsmith-volume-baseline-20261111-01a1a3df.json`, SHA-256 `14dbe7007c704f2f15aa673dfae0c53812401ff767d3c43cb6297390d049549b`. It contains aggregate counts, public source identities and safe log pointers, not raw API bodies, private trace names, prompts or credentials.
