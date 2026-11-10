# Grok LangSmith hook deployment

Approved scope: reuse the extracted LangSmith Node hook engine, adapt all 15 supported Grok hook events, deploy through fleet managed configuration and launcher, and retain native event tracing.

1. Vendor the MIT-licensed shared engine at archive version 0.6.2 with provenance. Extend its coding-agent metadata contract with the truthful `grok` integration.
2. Implement a fail-open, stdout-silent Grok capture adapter and detached delivery worker. Preserve session, prompt, tool and child-session identities; do not infer model calls or token usage without transcript evidence. Pin delivery to the private LangSmith API and project `ApeXAI`, without replicas or credential persistence.
3. Build a self-contained Linux x64 baseline Bun executable from integrity-pinned dependencies in the internal npm registry. Developer machines need neither Node nor Bun installed. Keep copied assets and runtime state host-local and private to each user.
4. Register all canonical hook points additively in managed_config.toml. Hydrate the immutable managed release from apexai.sh after the existing native tracing environment block. Respect the hook opt-out and preserve personal hooks, Cognee and language-server configuration.
5. Test event translation, lifecycle ordering, concurrency, interruption, errors, cancellation, subagents, compaction, redaction, permissions, retry and fail-open behavior. Run existing launcher and configuration regressions, then perform fresh real harness sessions and confirm hook traces in private LangSmith while verifying that the native binary and exporter settings remain unchanged.
6. Back up live deployment files, publish a checksummed immutable fleet release, and atomically update configuration and launcher. Record provenance, validation evidence and rollback instructions. Use local Git for the Bitbucket repository; do not use GHE MCP or Beads.
