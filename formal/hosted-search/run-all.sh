#!/usr/bin/env bash
# All three layers, offline. Usage: formal/hosted-search/run-all.sh
# Needs java (TLC 1.8.0 jar at $TLA2TOOLS) and node >= 20 with `npm ci` done here.
set -u
cd "$(dirname "$0")"
rc=0
echo "== tlc (spec/expect.tsv)"; spec/run-all.sh || rc=1
echo "== fast-check properties"; node --test test/*.test.mjs 2>&1 | rg '^(ok|not ok|# (tests|pass|fail))' || true
node --test test/*.test.mjs > /dev/null 2>&1 || rc=1
echo "== trace checker (traces PASS, mutants KILLED)"; node checker/run-all.mjs || rc=1
exit $rc
