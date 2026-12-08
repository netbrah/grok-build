#!/usr/bin/env bash
# Sequential TLC over persist-ack-cfgs.txt + the 15 StaleHistoryRetry rows it mirrors (knob off).
# usage: JAVA=/path/to/java TLA2TOOLS=/path/to/tla2tools.jar ./run-persist-ack.sh
set -u
cd "$(dirname "$0")"
JAVA=${JAVA:-java}; JAR=${TLA2TOOLS:-/workspace/harness-lab/tools/tla2tools.jar}
OUT=logs/persist-ack; mkdir -p "$OUT"
SUM=$OUT/summary.tsv; printf 'name\tmodule\texit\tresult\tgenerated\tdistinct\tdepth\tfinished\n' > "$SUM"
list() {
  cat persist-ack-cfgs.txt
  for v in u1a u2a u3a; do
    for r in admitted_lateack__MB_C1 big__MB_C1 admitted_native__MB_C2 big__MB_C2 unadmitted_skew__MB_R22; do
      echo "SHR_${v}_${r}"; done; done
}
for n in $(list); do
  case $n in BD_*) m=BlobDurable;; PA_*) m=PersistAck;; SHR_*) m=StaleHistoryRetry;; esac
  ( cd spec && timeout 600 "$JAVA" -Xmx4g -XX:+UseParallelGC -XX:ParallelGCThreads=2 -XX:CICompilerCount=2 \
      -cp "$JAR" tlc2.TLC -deadlock -workers ${WORKERS:-4} -noGenerateSpecTE \
      -metadir "/tmp/tlc-pa-$n" -config "../cfg/$n.cfg" "$m.tla" ) > "$OUT/$n.log" 2>&1
  e=$?
  f=$OUT/$n.log
  r=$(grep -o -m1 -E 'No error has been found|Invariant [A-Za-z0-9_]+ is violated|Temporal propert[a-z]* [A-Za-z0-9_]* *(was|were) violated' "$f" || echo ERROR)
  c=$(grep -E 'states generated,' "$f" | tail -1 | sed -E 's/^.*: //; s/^([0-9]+) states generated, ([0-9]+) distinct states found.*/\1\t\2/')
  d=$(grep -o -E 'depth of the complete state graph search is [0-9]+' "$f" | grep -o '[0-9]*$')
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$n" "$m" "$e" "$r" "$c" "${d:-}" "$(grep -c 'Finished in' "$f")" >> "$SUM"
  rm -rf "/tmp/tlc-pa-$n"
done
echo "done $(wc -l < "$SUM")"
