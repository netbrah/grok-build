#!/usr/bin/env bash
# Runs every row of expect.tsv (cfg, module, expected) through TLC.
# expected = "ok" (no violation) or the invariant that must be violated.
# Usage: spec/run-all.sh [cfg-name-substring]   Logs: $LOGDIR (default /tmp/formal-hosted-search).
# Jar: $TLA2TOOLS, default /workspace/harness-lab/tools/tla2tools.jar (TLC 1.8.0).
set -u
cd "$(dirname "$0")"
JAR=${TLA2TOOLS:-/workspace/harness-lab/tools/tla2tools.jar}
LOGDIR=${LOGDIR:-/tmp/formal-hosted-search}
mkdir -p "$LOGDIR"
filter=${1:-}
fail=0
printf '%-48s %-10s %-26s %s\n' cfg result expected "generated/distinct/depth"
while IFS=$'\t' read -r cfg mod expect; do
  [[ -n $filter && $cfg != *$filter* ]] && continue
  log="$LOGDIR/$cfg.log"
  java -XX:+UseParallelGC -cp "$JAR" tlc2.TLC -workers 1 \
    -metadir "$LOGDIR/meta-$cfg" -noGenerateSpecTE \
    -config "$cfg.cfg" "$mod.tla" > "$log" 2>&1
  viol=$(rg -o 'Invariant (\S+) is violated' -r '$1' "$log" | head -1)
  gen=$(rg -o '^([0-9,]+) states generated, ([0-9,]+) distinct' -r '$1/$2' "$log" | tail -1)
  depth=$(rg -o 'depth of the complete state graph search is ([0-9]+)' -r '$1' "$log" | tail -1)
  [[ -z $depth ]] && depth=$(rg -c '^State [0-9]+:' "$log")
  if rg -q 'Parsing or semantic analysis failed|Error: (?!Invariant|The behavior)' -P "$log"; then got=error
  elif [[ -n $viol ]]; then got=$viol
  else got=ok; fi
  if [[ $got == "$expect" ]]; then res=PASS; else res=FAIL; fail=1; fi
  printf '%-48s %-10s %-26s %s\n' "$cfg" "$res" "$expect" "${gen:-?}/${depth:-?}"
done < expect.tsv
exit $fail
