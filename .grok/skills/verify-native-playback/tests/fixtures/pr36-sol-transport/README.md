# Sol transport retry fixture

This fixture copies the HTTP status records from `resp-002.jsonl` through `resp-014.jsonl` in PR #36's first combined run.

Source directory:
`/Users/palanisd/k5s6-verification-evidence/PR36-4adb4a24-final-20261205T162930Z/live/20261205T163728.699859Z-PR36-4adb4a24-final/redteam/k5s6-smoke-sol/wire/`

The first twelve responses contain HTTP 502 status records only. The final response retains HTTP 200 and the `response.completed` event with its completed status and frame index. Headers, error bodies, content events, and reasoning ciphertext are omitted. No reasoning ciphertext is retained.

`tests/evidence/transport-retries/copy_fixture.py` regenerates the fixture from that capture. Tests provide minimal requests and matching outer capture records. The production adapter and invariant checker remain in the test path.

The required case-insensitive raw-key and literal `CODEX_LLM_PROXY_KEY` sweeps both returned zero fixture hits.
