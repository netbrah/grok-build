#!/usr/bin/env bash
# FOR-8 runner: one cfg at a time, foreground, -Xmx1000m, 1 worker. Usage: ./run-list.sh <summary-tag> <glob>...
# Appends to logs/summary-<tag>.tsv. Stops if MemAvailable < 1400 MB before a cfg.
#
# Memory probe (KiB, then floored to MB as before):
#   SKIP_MEM_CHECK=1     skip the 1400 MB check
#   MEM_AVAIL_KIB, MEM_AVAILABLE_KIB, or MEM_TOTAL_KIB
#                        use this many KiB instead of probing the host
#   else Darwin          sysctl -n hw.memsize (bytes, converted to KiB; total RAM)
#   else Linux           /proc/meminfo MemAvailable (unchanged)
set -u
cd "$(dirname "$0")"

mem_avail_mb() {
  local kib
  if [ -n "${MEM_AVAIL_KIB:-}" ]; then
    kib=$MEM_AVAIL_KIB
  elif [ -n "${MEM_AVAILABLE_KIB:-}" ]; then
    kib=$MEM_AVAILABLE_KIB
  elif [ -n "${MEM_TOTAL_KIB:-}" ]; then
    kib=$MEM_TOTAL_KIB
  elif [ "$(uname -s)" = Darwin ]; then
    kib=$(( $(sysctl -n hw.memsize) / 1024 ))
  else
    awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo
    return
  fi
  echo $(( kib / 1024 ))
}

tag=$1; shift
for pat in "$@"; do
  for cfg in cfg/$pat.cfg; do
    [ -e "$cfg" ] || continue
    if [ -z "${SKIP_MEM_CHECK:-}" ]; then
      avail=$(mem_avail_mb)
      if [ "$avail" -lt 1400 ]; then echo "STOP low memory ${avail}MB before $cfg" | tee -a "logs/summary-$tag.tsv"; exit 3; fi
    fi
    JOPTS="-Xmx1000m" WORKERS=1 SUMMARY="one-$tag" ./run-all.sh "$(basename "$cfg" .cfg)" >/dev/null
    cat "logs/summary-one-$tag.tsv" >> "logs/summary-$tag.tsv"
  done
done
rm -f "logs/summary-one-$tag.tsv"
