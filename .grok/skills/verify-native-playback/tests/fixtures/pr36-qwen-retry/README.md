# PR36 Qwen retry fixture

Source: `/Users/palanisd/k5s6-verification-evidence/PR36-7b949a91-20261204T014402Z/live-run/redteam/`.

The two verdicts and 29 response captures are copied unchanged. The report contains only the canonical Qwen row's ID, status, and attempt. Requests, configuration, and other cases are omitted. Tests supply the remaining roster and parsed native-search evidence.

Attempt 1 failed with 14 HTTP 503 responses and one HTTP 200 response. Attempt 2 passed with 12 HTTP 503 responses and two HTTP 200 responses. The canonical report records attempt 2 as PASS.

The fixture passed the case-insensitive `sk` credential sweep and the literal `CODEX_LLM_PROXY_KEY` sweep.
