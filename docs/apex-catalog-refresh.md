# APEX catalog refresh: GPT 6.1 and Gemini classes

The operator approved replacing the GPT-6 Sol base and 1M rows with
`gpt-6.1-sol` and `gpt-6.1-sol-1m`. The existing GPT-6 Luna remains.
The proxy capture on 2026-10-12 reports 85 models and 176 deployments;
the latest exposed Gemini classes are `gemini-3.1-pro-preview` (Pro),
`gemini-3.8-flash` (Flash), and `gemini-3.5-flash-lite` (Flash-Lite).
Flash-Lite joins the curated menu. The Sol fleet windows remain 262144
and 1048576; generation supplies the output-token limits. Existing role
pins and unrelated curated models retain their settings.

The catalog change uses the generated capture, curated overlay, merged
model catalog, and drift report. Live validation exposed a Google stream
decoder gap: proxy Gemini SSE omits `sequence_number`, but the Google
family selected the strict decoder. A Google decoder variant reuses the
existing gateway field repairs while retaining fatal malformed/unknown
events and provider-neutral replay. A Google-only type guard rejects
non-string reasoning aliases while preserving existing absent-field
defaults. The captured SSE fixture and client
tests validate the repair.
The operator clarified that `.apexai` remains the primary home. The
launcher links only `~/.grok/docs -> ~/.apexai/docs`. The homes themselves
stay separate. An existing real docs directory is saved under a unique
`~/.grok/docs.before-apexai.*` backup before linking; existing links and
files are preserved. A filesystem lock serializes concurrent launches.
User homes are examined read-only during development, and all launch
tests run with temporary homes.

Validation uses a fresh three-call proxy capture with the APEX credential,
the existing schema/curation gate, a baseline check that fails while the
new Sol and Flash-Lite rows are absent, and live Responses requests for
the new rows. Hermetic launcher tests cover the agreed home-path cases,
including repeat launches, concurrent launches, failed-link rollback,
and conflicts. Catalog fixture groups run independently; refreshed
model-count assertions and checkout-independent digest discovery
assertions retain the existing contract checks.

The build uses the existing Linux release checkout, Rust 1.94.1, and
`cargo build --release --locked --offline -p xai-grok-pager-bin
--features xai-grok-shell/apex-deploy`. The build checkout must match the
canonical source except for its existing installer fix. No remote Git
operations occur.

Before deployment, the staged binary must list and run the requested
models with the baked catalog and APEX credentials. The live managed
config, installer, rules, and bundled link are preserved. The previous
binary and launcher are archived before atomic binary-first and
launcher-second replacement, followed by live inference and docs-alias
checks. Durable status and evidence belong to Beads issue `apex-1r8.13`.
