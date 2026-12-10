#!/bin/bash
# usage: TLA2TOOLS=<tla2tools.jar> ./run-box-list.sh <Module> <list> <outdir> [parallel]
# one TLC per row, -workers 1, row cfg in cfg/<row>.cfg, log in <outdir>/<row>.log
M=$1; L=$2; O=$3; P=${4:-4}; J=${TLA2TOOLS:?set TLA2TOOLS}
mkdir -p "$O"
one() { d=$(mktemp -d); java -XX:+UseParallelGC -Xmx1g -cp "$J" tlc2.TLC -noGenerateSpecTE -workers 1 -metadir "$d" -config cfg/$1.cfg spec/$M.tla > "$O/$1.log" 2>&1; rm -rf "$d"; }
export -f one; export J M O
xargs -P "$P" -I{} bash -c 'one {}' < "$L"
