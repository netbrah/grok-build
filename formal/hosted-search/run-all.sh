#!/usr/bin/env bash
# All three layers, offline.
#   formal/hosted-search/run-all.sh             TLC + fast-check + trace checker (box)
#   formal/hosted-search/run-all.sh --node-only fast-check + trace checker (no java needed)
# TLC needs java and the jar at $TLA2TOOLS. Without them, use --node-only and rerun
# TLC on the box with tlc-at-sha.sh <sha>. No rg needed.
set -u
cd "$(dirname "$0")"
rc=0
if [[ ${1:-} == --node-only ]]; then echo "== tlc: skipped (--node-only); rerun on the box: ./tlc-at-sha.sh <sha>"
else echo "== tlc (spec/expect.tsv)"; spec/run-all.sh || rc=1; fi
echo "== fast-check properties"
node --test test/*.test.mjs > /tmp/formal-hs-node-test.log 2>&1 || rc=1
grep -E '^(ok|not ok|# (tests|pass|fail))' /tmp/formal-hs-node-test.log
echo "== trace checker (traces PASS, mutants KILLED)"; node checker/run-all.mjs || rc=1
exit $rc
