# APEX proxy credential and launcher defaults

The fleet build must resolve its baked model credentials from
`APEX_LLM_PROXY_KEY`. A different `CODEX_LLM_PROXY_KEY` must not override
that key. Explicit endpoint and per-model credential configuration retains
its existing precedence.

The current deployment reproduced the problem on 2026-10-12: with only the
APEX key, `gpt-6-sol` returned `ACK`; adding an invalid CODEX key produced
HTTP 403. Inference also succeeded with all five legacy launcher exports
absent: `GROK_XAI_API_BASE_URL`, `GROK_CLIENT_NAME`, `GROK_CLIENT_VERSION`,
`XAI_API_KEY`, and `APEX_UA`.

The implementation changes the `apex-deploy` endpoint default to a single
APEX key, updates the catalog generator's default key name, and removes
those redundant launcher assignments. The home, managed configuration,
credential refresh, MCP environment, and network setup remain necessary.

Verification covers every baked row with conflicting keys, CODEX-only
environments, explicit credential overrides, launcher argument and
environment forwarding, catalog validation, and bare-key inference on both
Responses and Messages. The release is built with
`cargo build --release -p xai-grok-pager-bin --features xai-grok-shell/apex-deploy`.
The build host uses its installed Rust 1.94.1 and the existing release cache.

Stage the binary and launcher together, verify their hashes and runtime
behavior, archive the current deployment, then replace the live files by
rename. The binary is replaced first so both launcher versions can run
throughout the update. Durable status and test receipts belong to
Beads issue `apex-1r8.12`.
