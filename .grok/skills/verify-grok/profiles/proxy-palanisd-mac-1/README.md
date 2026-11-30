# Proxy profile: redacted.invalid

**VERIFIED-LIVE — proxy environment only.** This is the origin Mac with the redacted.invalid and APEX configuration. It is not the M4 Max grok-bot and not a first-party provider proof.

`profile.json` owns all machine-specific paths, hosts, CA, credential-variable names, model roles, budgets, worktree/case locations and receipt locations. The controller reads the operator config at init, sanitizes it and records its actual hash; `config_rows` is an orientation snapshot, not a second editable catalogue.

## Select and launch

Use `--profile proxy-redacted.invalid`. `profile --shell` exports public variables such as `VERIFY_EVIDENCE_ROOT`, `VERIFY_BINARY`, `VERIFY_CONFIG`, `VERIFY_CA_BUNDLE`, `VERIFY_REDTEAM_ROOT`, `SMOKE_MODEL`, `OPENAI_MODEL`, `ANTHROPIC_MODEL`, `GEMINI_MODEL` and native-search roles. It never exports secret values.

The installed binary pin is `grok 1.0.45 (e5a5ce0fe30a)`, SHA-256 `14cf2bb7b50b6eea8efa7506e4d7afd3f06b2b65e38d1b9227c58790053d947b`. No build or installation is part of verification. The configured CA is copied into the private home and exported through `GROK_EXTRA_CA_BUNDLE` and `SSL_CERT_FILE`.

The current code checkout is `/Users/redacted.invalid/Projects/upstream/wt/grok-verify-skill`; the complete redteam cases/runner live in `/Users/redacted.invalid/Projects/upstream/wt/grok-build-responses/smoke/redteam`. They are deliberately separate. Cargo/Rustup homes remain `/Users/redacted.invalid/.cargo` and `/Users/redacted.invalid/.rustup`, even though HOME/GROK_HOME are isolated. No Cargo command is run.

## Reachability and rows

The catalogue/proxy origin is `https://llm-proxy-api.ai.eng.redacted.invalid.com`, with inference under `/v1` and native Gemini under `/v1beta`. Doctor checks `CODEX_LLM_PROXY_KEY` presence without printing it and makes an authenticated metadata GET. The profile's APEX source config also contains direct Qwen aliases; the original nine-case harness owns their routing. Nothing verified live by this generation is relabeled first-party.

Native Messages roles use Opus/Sonnet; native Responses uses Sol/Luna/Terra; Gemini roles use the native backend with code execution. Folded window menus replace old `-1m` aliases. Consult the live sanitized config for the exact row under test, not a stale row snapshot.

## Budgets and surfaces

- Ordinary headless smoke: at most two forwarded POSTs, including the initial title call.
- Full native-search/compaction ACP recipes: up to twelve POSTs when that feature is authorized; Gemini cold proof uses eight.
- The exact nine-case regression is a separate eighty-call authorization, not a skill-generation smoke.
- Baked fallback disables both remote catalogue endpoints in the profile and removes semantic row overrides. Its row/menu proof sends no inference prompt.

## Receipt locations

All existing receipts are enumerated in `profile.json.evidence_runs` under `/Users/redacted.invalid/grok-verify-evidence`. The original cold run proved three completed primary 200 requests, successful native execution and exact replay, then Opus switching; metadata/title calls were excluded. The deliberately missing-code-execution scenario failed only the declaration check, and restoring the private config with `-c` passed. The baked rows/windows proof had zero POSTs. Temp roots were removed while evidence survived.

Prior feature drivers and reports are under `/Users/redacted.invalid/Projects/upstream/grok/plans/items/ship-gemini-merge`: `CATALOGUE-FLIP-r1.md`, `GEMINI-CODE-EXEC-r1.md`, `NATIVE-SEARCH-FIX-r1.md`, `TOOLSEARCH-AB-MIN-r1.md` and their `.scratch` drivers. The inherited nine-case e5a5ce0f report is the `regression_report` path in the JSON profile. These are provenance, not a claim that every new wrapper was freshly exercised.

## Explicit-profile retest

The profile layer ran live at `evidence_runs.profile_layer` after restructuring: explicit selection and public-variable export, private init, authenticated doctor, one marker turn, evidence, cleanup and surviving evidence recheck. It returned one primary 200 POST; one title POST and one metadata GET were separately recorded, so the two-POST cap held. Source config and installed binary were unchanged, and `/private/tmp/verify-grok-i9xxqjn_` was removed. Credential sweeps were clean. No first-party endpoint was contacted.
