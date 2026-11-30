#!/usr/bin/env bash
# FOR-8 runner: one cfg at a time, foreground, -Xmx1000m, 1 worker. Usage: ./run-list.sh <summary-tag> <glob>...
# Appends to logs/summary-<tag>.tsv. Stops if MemAvailable < 1400 MB before a cfg.
set -u
cd "$(dirname "$0")"
tag=$1; shift
for pat in "$@"; do
  for cfg in cfg/$pat.cfg; do
    [ -e "$cfg" ] || continue
    avail=$(awk '/MemAvailable/{print int($2/1024)}' /proc/meminfo)
    if [ "$avail" -lt 1400 ]; then echo "STOP low memory ${avail}MB before $cfg" | tee -a "logs/summary-$tag.tsv"; exit 3; fi
    JOPTS="-Xmx1000m" WORKERS=1 SUMMARY="one-$tag" ./run-all.sh "$(basename "$cfg" .cfg)" >/dev/null
    cat "logs/summary-one-$tag.tsv" >> "logs/summary-$tag.tsv"
  done
done
rm -f "logs/summary-one-$tag.tsv"
