#!/usr/bin/env bash
# r3 C/D runner (module in ../spec): one cfg at a time behind mem-guard, -Xmx1200m, 1 worker, -deadlock.
# usage: ./run.sh <Module> <summary-tag> <glob>...   -> logs/<cfg>.log, logs/summary-<tag>.tsv
set -u; cd "$(dirname "$0")"; mod=$1; tag=$2; shift 2
JAR=/workspace/harness-lab/tools/tla2tools.jar
for pat in "$@"; do for c in cfg/$pat.cfg; do [ -e "$c" ] || continue; n=$(basename "$c" .cfg)
  [ -n "${SKIPDONE:-}" ] && grep -q "^$n	" "logs/summary-$tag.tsv" 2>/dev/null && continue
  for i in $(seq 1 40); do
    (cd ../spec && /workspace/harness-lab/scripts/mem-guard.sh --min-gib 4 -- java -Xmx1200m -XX:+UseParallelGC -cp "$JAR" tlc2.TLC \
      -workers 1 -deadlock -noGenerateSpecTE -metadir "/tmp/tlc-r3-$n" -config "../r3/$c" "$mod.tla" > "../r3/logs/$n.log" 2>&1)
    rc=$?; [ $rc -ne 75 ] && break; sleep 20; done
  rm -rf "/tmp/tlc-r3-$n"
  r=$(grep -oE "Invariant [A-Za-z0-9_]+ is violated|No error has been found" "logs/$n.log" | head -1)
  [ -z "$r" ] && r="ERROR"; case "$r" in No*) v=P;; Inv*) v=V;; *) v=E;; esac
  g=$(grep -oE "^[0-9,]+ states generated" "logs/$n.log" | tail -1 | grep -oE "^[0-9,]+" | tr -d ,)
  s=$(grep -oE "[0-9,]+ distinct states found" "logs/$n.log" | tail -1 | grep -oE "^[0-9,]+" | tr -d ,)
  d=$(grep -oE "depth of the complete state graph search is [0-9]+" "logs/$n.log" | grep -oE "[0-9]+$")
  t=$(grep -cE '^State [0-9]+:' "logs/$n.log")
  f=$(grep -c "Finished in" "logs/$n.log")
  printf "%s\t%s\t%s\t%s\t%s\ttrace=%s\tfin=%s\n" "$n" "$v" "$g" "$s" "$d" "$t" "$f" | tee -a "logs/summary-$tag.tsv"
done; done
