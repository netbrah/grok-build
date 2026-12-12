#!/usr/bin/env bash
# Box-side rerun of the formal layer at a grok-build commit (e.g. each job head).
#   formal/hosted-search/tlc-at-sha.sh <sha> [trace.jsonl ...]
# 1. adds a detached temp worktree of <sha> (fetching it from origin if missing),
# 2. uses that commit's formal/hosted-search if it has one, else overlays this
#    script's copy (the job branches do not carry formal/ until the PR lands),
# 3. runs TLC (spec/run-all.sh), the fast-check layer and the trace checker,
#    then check-trace.mjs on any trace files given (bodies dumped from that
#    sha's encoded-request tests or verify-grok captures),
# 4. writes a summary to $OUT (default /tmp/formal-at-<sha7>/summary.txt) and
#    removes the worktree. Offline; needs java, the TLC jar ($TLA2TOOLS), node, npm.
# The TLA+ models do not read the Rust: only the trace files tie a run to <sha>.
set -u
sha=${1:?usage: tlc-at-sha.sh <sha> [trace.jsonl ...]}; shift
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
git -C "$repo" cat-file -e "$sha^{commit}" 2>/dev/null || git -C "$repo" fetch -q origin "$sha" || { echo "cannot fetch $sha" >&2; exit 2; }
full=$(git -C "$repo" rev-parse "$sha^{commit}"); s7=${full:0:8}
wt=$(mktemp -d "/tmp/formal-wt-$s7.XXXX"); OUT=${OUT:-/tmp/formal-at-$s7}; mkdir -p "$OUT"
cleanup() { git -C "$repo" worktree remove --force "$wt" >/dev/null 2>&1; rm -rf "$wt"; }
trap cleanup EXIT
git -C "$repo" worktree add -q --detach "$wt" "$full"
if [[ -d $wt/formal/hosted-search ]]; then src="sha's own"; else
  src="overlay from $(git -C "$repo" rev-parse --short HEAD)"; mkdir -p "$wt/formal"
  mkdir -p "$wt/formal/hosted-search"; (cd "$here" && tar --exclude=node_modules -cf - .) | (cd "$wt/formal/hosted-search" && tar -xf -); fi
cd "$wt/formal/hosted-search"
rc=0
{ echo "sha: $full"; echo "formal layer: $src"; date; } > "$OUT/summary.txt"
npm ci --no-audit --no-fund >/dev/null 2>&1 || { echo "npm ci failed" | tee -a "$OUT/summary.txt"; exit 2; }
LOGDIR="$OUT/tlc" spec/run-all.sh >> "$OUT/summary.txt" 2>&1 || rc=1
node --test test/*.test.mjs 2>&1 | grep -E '^# (tests|pass|fail)' >> "$OUT/summary.txt"; node --test test/*.test.mjs >/dev/null 2>&1 || rc=1
node checker/run-all.mjs >> "$OUT/summary.txt" 2>&1 || rc=1
for t in "$@"; do node checker/check-trace.mjs "$(cd "$OLDPWD" && realpath "$t")" >> "$OUT/summary.txt" 2>&1 || rc=1; done
echo "exit=$rc" >> "$OUT/summary.txt"
cat "$OUT/summary.txt"
exit $rc
