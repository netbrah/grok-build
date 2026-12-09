#!/bin/bash
# usage: JAVA=<java> TLA2TOOLS=<jar> JOBS=<n> ./run-mac-5b.sh <batch: "Module row" per line> <outdir>
# one TLC per row (-workers 1); logs path-stripped (Parsing file lines keep the module name only)
cd "$(dirname "$0")"; B=$1; O=$2; mkdir -p "$O"
export JAVA=${JAVA:-java} J=${TLA2TOOLS:?} O
one() { m=$1; n=$2; d=$(mktemp -d); ( cd spec && timeout 1800 "$JAVA" -Xmx2g -XX:+UseParallelGC -XX:ParallelGCThreads=1 -cp "$J" tlc2.TLC -workers 1 -noGenerateSpecTE -metadir "$d" -config "../cfg/$n.cfg" "$m.tla" ) 2>&1 | sed -E 's#^Parsing file .*/([A-Za-z0-9_]+\.tla)\)?$#Parsing file \1#; s#/(Users|private|var|tmp)/[^ ]*##g' > "$O/$n.log"; rm -rf "$d"; }
export -f one
xargs -P "${JOBS:-12}" -L 1 bash -c 'one "$0" "$1"' < "$B"
echo "== done $(ls "$O" | wc -l)"
