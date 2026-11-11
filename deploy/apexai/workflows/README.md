# Preserved LangSmith research workflow templates

These are operator research definitions, not fleet runtime dependencies or authorization to resume tracing.

- `langsmith-meeting-research.rhai` matches the completed 2026-11-11 source-research run, SHA-256 `f014ad90ae487406911c07eac3a433d8bce7405a26d6204bf142e0f2b2e90017`.
- `langsmith-postmortem.rhai` is a sanitized reusable template, SHA-256 `9870c9e52596de6fe3f7e28599032a777051ce249571dde97f73c536297c5a74`. Financial details are intentionally excluded. It differs from the private executed projection, SHA-256 `e877d021cd6c8eeef939030b5348d85e245da0dd2566a00efdf247aef7811dad`; completion of that run does not certify this edited template.

Both require an explicit `model=claude-opus-5.5` argument and the declared evidence directory. They use four independent readers, verification and synthesis, with a six-agent budget, no context fork and report-only write scopes. The source/data/API/model/credential restrictions in their prompts are part of their work contract, not a filesystem sandbox.

Launch only through the workflow tool after reviewing source/evidence scope and validating representative arguments. The local canned validation host does not supply the required `complete`/`artifact` fields; the performed smoke checks reached `RESULT-UNVERIFIED:complete`. This confirms the guard boundary was reached, not a live schema/report proof. The completed meeting run supplied and checked all six real reports. Preserve this distinction rather than weakening artifact guards to force a canned green.

Watch every launched run for completed, failed and paused states. A paused or incomplete run is not a completed research deliverable. Independently read final artifacts and reconcile stale source/version/timing claims against current absolute source roots and safe receipts.

Private execution projections and research reports remain under the operator's session/operations directories. User content, credential material, private financial details and internal response drafts do not belong in Git. These templates send no external communications; nothing in a report approves outreach, deployment, experiments or tracing re-enablement.
