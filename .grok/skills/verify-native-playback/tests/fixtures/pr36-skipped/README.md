# PR36 partial evidence fixture

Source: `/Users/palanisd/k5s6-verification-evidence/PR36-bef53719-20261204T011340Z/live-run`.

The three `redteam/*/verdict.json` files are unchanged copies of the skipped cases. `roster.json` keeps their IDs. `summary.json` keeps only the five identity fields that the adapter reads. There are no session directories, matching the skipped evidence layout.

The adjacent `pr36-failed-history.jsonl` is an unchanged copy of `redteam/k5s6-native-opus-2turn-v2/session/chat_history.jsonl` from the same run. It has no captured primary requests or native blobs in the test layout.

Tests copy these files into a temporary directory under `tests/` and sweep the copy for credential shapes and secret-named environment values. No provider calls are made.
