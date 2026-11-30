#!/usr/bin/env bash
# Runs TLC on cfg/<glob>. Usage: ./run-all.sh ['SHR_*'] ; logs in logs/, one line each in logs/summary.tsv.
# Needs java and tla2tools.jar (run with TLC2 2026.11.19 rev bc1b506) (TLA2TOOLS=/path/to/tla2tools.jar).
set -u
cd "$(dirname "$0")"
JAR=${TLA2TOOLS:-/workspace/harness-lab/tools/tla2tools.jar}
mkdir -p logs
pat=${1:-*}
for cfg in cfg/$pat.cfg cfg-reuse/$pat.cfg ${PENDING:+cfg-pending/$pat.cfg}; do
  [ -e "$cfg" ] || continue
  name=$(basename "$cfg" .cfg)
  case $name in
    SHR_*) tla=StaleHistoryRetry ;; SA_*) tla=SiteAgreement ;; NP_*) tla=NativePlayback ;;
    SR_f1_*) tla=StripRetry ;; SR_f2_*) tla=ReplayCutover ;; TR_*) tla=$name ;;
    RT_*) tla=R23Turn ;; FL_*) tla=FormLatch ;; FC_*) tla=CipherSwitch ;; OH_*) tla=OwnerHelper ;;
    *) echo "unknown $name" >&2; continue ;;
  esac
  ( cd spec && timeout 600 java ${JOPTS:-} -XX:+UseParallelGC -cp "$JAR" tlc2.TLC -deadlock -workers ${WORKERS:-4} -noGenerateSpecTE \
      -metadir "/tmp/tlc-np-$name" -config "../$cfg" "$tla.tla" ) > "logs/$name.log" 2>&1
  ec=$?
  res=$(grep -oE "Invariant [A-Za-z0-9_]+ is violated|No error has been found|Error: .*" "logs/$name.log" | head -1)
  gen=$(grep -oE "^[0-9,]+ states generated" "logs/$name.log" | tail -1 | grep -oE "^[0-9,]+")
  dis=$(grep -oE "[0-9,]+ distinct states found" "logs/$name.log" | tail -1 | grep -oE "^[0-9,]+")
  dep=$(grep -oE "depth of the complete state graph search is [0-9]+" "logs/$name.log" | grep -oE "[0-9]+$")
  printf "%s\t%s\t%s\t%s/%s/%s\n" "$name" "$ec" "${res:-?}" "${gen:-?}" "${dis:-?}" "${dep:-?}"
done | tee "logs/summary-${SUMMARY:-run}.tsv"
