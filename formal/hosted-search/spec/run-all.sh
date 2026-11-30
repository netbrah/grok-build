#!/usr/bin/env bash
# Runs every row of expect.tsv (cfg, module, expected) through TLC.
# expected = "ok" (no violation) or the invariant that must be violated.
# Usage: spec/run-all.sh [cfg-name-substring]   Logs: $LOGDIR (default /tmp/formal-hosted-search).
# Jar: $TLA2TOOLS, default /workspace/harness-lab/tools/tla2tools.jar (TLC2 2026.11.19 rev bc1b506). Needs java; grep/sed only.
set -u
cd "$(dirname "$0")"
JAR=${TLA2TOOLS:-/workspace/harness-lab/tools/tla2tools.jar}
LOGDIR=${LOGDIR:-/tmp/formal-hosted-search}
command -v java >/dev/null || { echo "spec/run-all.sh: no java on PATH; TLC not run" >&2; exit 3; }
[[ -f $JAR ]] || { echo "spec/run-all.sh: no TLC jar at $JAR (set TLA2TOOLS); TLC not run" >&2; exit 3; }
mkdir -p "$LOGDIR"
filter=${1:-}
fail=0
printf '%-44s %-6s %-26s %s\n' cfg result expected "generated/distinct/depth"
while IFS=$'\t' read -r cfg mod expect; do
  [[ -n $filter && $cfg != *$filter* ]] && continue
  log="$LOGDIR/$cfg.log"
  java -XX:+UseParallelGC ${TLC_JAVA_OPTS:--Xmx1500m -XX:MaxDirectMemorySize=512m} -cp "$JAR" tlc2.TLC -workers 1 \
    -metadir "$LOGDIR/meta-$cfg" -noGenerateSpecTE \
    -config "$cfg.cfg" "$mod.tla" > "$log" 2>&1
  viol=$(sed -n 's/^Error: Invariant \([^ ]*\) is violated.*/\1/p' "$log" | head -1)
  gen=$(sed -n 's/^\([0-9,]*\) states generated, \([0-9,]*\) distinct.*/\1\/\2/p' "$log" | tail -1)
  depth=$(sed -n 's/.*depth of the complete state graph search is \([0-9]*\).*/\1/p' "$log" | tail -1)
  [[ -z $depth ]] && depth=$(grep -c '^State [0-9]*:' "$log")
  if grep -q -e 'Parsing or semantic analysis failed' -e '^Error: TLC' -e 'Exception' "$log"; then got=error
  elif [[ -n $viol ]]; then got=$viol
  elif grep -q 'Model checking completed. No error has been found' "$log"; then got=ok
  else got=incomplete; fi
  if [[ $got == "$expect" ]]; then res=PASS; else res=FAIL; fail=1; fi
  printf '%-44s %-6s %-26s %s\n' "$cfg" "$res" "$expect" "${gen:-?}/${depth:-?}"
done < expect.tsv
exit $fail
