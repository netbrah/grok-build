#!/usr/bin/env bash
# Sequential TLC over reconcile-cfgs.txt. Logs are made path-free: TLC's "Parsing file"
# header lines are rewritten to the module file name only.
# usage: [LIST=crash-cfgs.txt OUT=logs/reconcile-crash] JAVA=/path/to/java TLA2TOOLS=/path/to/tla2tools.jar ./run-reconcile.sh
set -u
cd "$(dirname "$0")"
JAVA=${JAVA:-java}; JAR=${TLA2TOOLS:?set TLA2TOOLS to tla2tools.jar}
LIST=${LIST:-reconcile-cfgs.txt}; OUT=${OUT:-logs/reconcile}; mkdir -p "$OUT"
SUM=$OUT/summary.tsv; printf 'name\tmodule\texit\tresult\tgenerated\tdistinct\tdepth\tfinished\n' > "$SUM"
for n in $(cat "$LIST"); do
  m=${MODULE:-Reconcile}
  ( cd spec && timeout 900 "$JAVA" -Xmx4g -XX:+UseParallelGC -XX:ParallelGCThreads=2 -XX:CICompilerCount=2 \
      -cp "$JAR" tlc2.TLC -deadlock -workers ${WORKERS:-4} -noGenerateSpecTE \
      -metadir "/tmp/tlc-rc-$n" -config "../cfg/$n.cfg" "$m.tla" ) > "$OUT/$n.raw" 2>&1
  e=$?
  sed -E 's#^Parsing file .*/([A-Za-z0-9_]+\.tla)\)?$#Parsing file \1#' "$OUT/$n.raw" > "$OUT/$n.log" && rm -f "$OUT/$n.raw"
  f=$OUT/$n.log
  r=$(grep -o -m1 -E 'No error has been found|Invariant [A-Za-z0-9_]+ is violated|Temporal propert[a-z]* [A-Za-z0-9_]* *(was|were) violated' "$f" || echo ERROR)
  c=$(grep -E 'states generated,' "$f" | tail -1 | sed -E 's/^.*: //; s/^([0-9]+) states generated, ([0-9]+) distinct states found.*/\1\t\2/')
  d=$(grep -o -E 'depth of the complete state graph search is [0-9]+' "$f" | grep -o '[0-9]*$')
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$n" "$m" "$e" "$r" "$c" "${d:-}" "$(grep -c 'Finished in' "$f")" >> "$SUM"
  rm -rf "/tmp/tlc-rc-$n"
done
echo "done $(wc -l < "$SUM")"
