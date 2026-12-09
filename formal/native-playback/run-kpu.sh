#!/bin/bash
# usage: JAVA=<java> TLA2TOOLS=<jar> JOBS=<n> ./run-kpu.sh <batch: "Module row" per line> <outdir>
# run-mac-5b.sh with one change: a row's cfg is looked up in cfg/ then cfg-pending/ (kp-u3 pending cfgs run unmodified).
cd "$(dirname "$0")"; B=$1; O=$2; mkdir -p "$O"
export JAVA=${JAVA:-java} J=${TLA2TOOLS:?} O
one() { m=$1; n=$2; d=$(mktemp -d); c="../cfg/$n.cfg"; [ -f "spec/$c" ] || c="../cfg-pending/$n.cfg"; ( cd spec && timeout 1800 "$JAVA" -Xmx2g -XX:+UseParallelGC -XX:ParallelGCThreads=1 -cp "$J" tlc2.TLC -workers 1 -noGenerateSpecTE -metadir "$d" -config "$c" "$m.tla" ) 2>&1 | sed -E 's#^Parsing file .*/([A-Za-z0-9_]+\.tla)\)?$#Parsing file \1#; s#/(Users|private|var|tmp)/[^ ]*##g' > "$O/$n.log"; rm -rf "$d"; }
export -f one
xargs -P "${JOBS:-12}" -L 1 bash -c 'one "$0" "$1"' < "$B"
echo "== done $(ls "$O" | wc -l)"
