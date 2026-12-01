#!/usr/bin/env bash
# r3 runner. Default (no env knobs): one cfg at a time behind mem-guard, -Xmx1200m, 1 worker, -deadlock (box behavior).
# usage: ./run.sh <Module> <summary-tag> <glob>...   -> logs/<cfg>.log, logs/summary-<tag>.tsv
# env knobs (all optional; defaults reproduce the box run):
#   JOBS=N        run N cfgs concurrently (xargs -P); summary rows then land in finish order, sort by name to compare
#   JAVA          java binary (default: java)
#   JAR           tla2tools.jar (default: the box lab path)
#   TLC_XMX       per-TLC heap (default 1200m)
#   TLC_WORKERS   per-TLC -workers (default 1; keep 1 so generated/depth match the box rows)
#   JAVA_EXTRA    extra JVM flags, e.g. "-XX:ParallelGCThreads=2 -XX:CICompilerCount=2" (default none)
#   MEMGUARD      mem-guard path; set empty to run without it (default: the box lab path)
#   TLC_TMP       parent of the per-cfg -metadir (default /tmp)
#   SKIPDONE=1    skip cfgs already in logs/summary-<tag>.tsv
# Mac recipe: JOBS=12 JAVA=/opt/homebrew/opt/openjdk/bin/java JAR=$HOME/Projects/harness-lab/tools/tla2tools.jar MEMGUARD= JAVA_EXTRA='-XX:ParallelGCThreads=2 -XX:CICompilerCount=2' ./run.sh ...
set -u; cd "$(dirname "$0")"
JAVA=${JAVA:-java}
JAR=${JAR:-/workspace/harness-lab/tools/tla2tools.jar}
TLC_XMX=${TLC_XMX:-1200m}; TLC_WORKERS=${TLC_WORKERS:-1}; JAVA_EXTRA=${JAVA_EXTRA:-}
MEMGUARD=${MEMGUARD-/workspace/harness-lab/scripts/mem-guard.sh}
TLC_TMP=${TLC_TMP:-/tmp}
export JAVA JAR TLC_XMX TLC_WORKERS JAVA_EXTRA MEMGUARD TLC_TMP

one() {  # one <Module> <tag> <cfg-path>
  mod=$1; tag=$2; c=$3; n=$(basename "$c" .cfg)
  [ -n "${SKIPDONE:-}" ] && grep -q "^$n	" "logs/summary-$tag.tsv" 2>/dev/null && return 0
  guard=(); [ -n "$MEMGUARD" ] && guard=("$MEMGUARD" --min-gib 4 --)
  for i in $(seq 1 40); do
    ${guard[@]+"${guard[@]}"} "$JAVA" -Xmx"$TLC_XMX" -XX:+UseParallelGC $JAVA_EXTRA -cp "$JAR" tlc2.TLC \
      -workers "$TLC_WORKERS" -deadlock -noGenerateSpecTE -metadir "$TLC_TMP/tlc-r3-$n" -config "$c" "$mod.tla" > "logs/$n.log" 2>&1
    rc=$?; [ $rc -ne 75 ] && break; sleep 20; done
  rm -rf "$TLC_TMP/tlc-r3-$n"
  r=$(grep -oE "Invariant [A-Za-z0-9_]+ is violated|No error has been found" "logs/$n.log" | head -1)
  [ -z "$r" ] && r="ERROR"; case "$r" in No*) v=P;; Inv*) v=V;; *) v=E;; esac
  g=$(grep -oE "^[0-9,]+ states generated" "logs/$n.log" | tail -1 | grep -oE "^[0-9,]+" | tr -d ,)
  s=$(grep -oE "[0-9,]+ distinct states found" "logs/$n.log" | tail -1 | grep -oE "^[0-9,]+" | tr -d ,)
  d=$(grep -oE "depth of the complete state graph search is [0-9]+" "logs/$n.log" | grep -oE "[0-9]+$")
  t=$(grep -cE '^State [0-9]+:' "logs/$n.log")
  f=$(grep -c "Finished in" "logs/$n.log")
  printf "%s\t%s\t%s\t%s\t%s\ttrace=%s\tfin=%s\n" "$n" "$v" "$g" "$s" "$d" "$t" "$f" | tee -a "logs/summary-$tag.tsv"
}

if [ "${1:-}" = --one ]; then shift; one "$@"; exit; fi   # xargs worker entry
mod=$1; tag=$2; shift 2
if [ "${JOBS:-1}" -gt 1 ]; then
  for pat in "$@"; do for c in cfg/$pat.cfg; do [ -e "$c" ] && printf '%s\n' "$c"; done; done |
    xargs -P "$JOBS" -n 1 ./run.sh --one "$mod" "$tag"
else
  for pat in "$@"; do for c in cfg/$pat.cfg; do [ -e "$c" ] || continue; one "$mod" "$tag" "$c"; done; done
fi
