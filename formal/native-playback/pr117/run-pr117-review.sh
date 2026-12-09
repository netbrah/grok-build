#!/usr/bin/env bash
# run-pr117-review.sh: the checks formal added on top of the PR 117 pack (harness-lab PR 117, head 3477b6fe).
#   JAVA, JAR   java and tla2tools.jar            PACK  checkout folder k5s6-7b-pack of the PR (for SideArm7b.tla and its cfgs)
#   OUT         output dir (default ./out)         JOBS  parallel TLC runs (default 4), each with -workers 1
# Rows: (1) SAU W_ cfgs, (2) SideArm7bFC fail-closed cfgs, (3) mutants in mutants/mutants.tsv.
set -euo pipefail
HERE="$(cd "$(dirname "$0")" && pwd)"; NP="$HERE/.."
JAVA="${JAVA:-java}"; JAR="${JAR:?set JAR}"; PACK="${PACK:?set PACK}"; OUT="${OUT:-$PWD/out}"; JOBS="${JOBS:-4}"
mkdir -p "$OUT/logs" "$OUT/rows"; export JAVA JAR PACK OUT HERE NP

tlc() { # workdir module cfgpath log
  ( cd "$1" && "$JAVA" -Xmx1200m -XX:+UseParallelGC -XX:ParallelGCThreads=1 -cp "$JAR" tlc2.TLC -workers 1 -noGenerateSpecTE -metadir "$1/st" -config "$3" "$2.tla" ) >"$4" 2>&1 || true
}
verdict() { # log -> hold|violated|error ; violated invariant/property name
  if ! grep -q 'Finished in' "$1"; then echo "error -"; return; fi
  if grep -q 'No error has been found' "$1"; then echo "hold -"; return; fi
  v="$(grep -m1 -oE '^Error: (Invariant|Action property|Temporal properties) [A-Za-z0-9_]+' "$1" | awk '{print $NF}')"
  if grep -qE '^Error: (Invariant .* is violated|Action property .* is violated)' "$1"; then echo "violated ${v:--}"; else echo "error -"; fi
}
stats() { g="$(grep -E 'states generated' "$1" | tail -1 | awk '{print $1}' | tr -d ',')"; d="$(grep -E 'states generated' "$1" | tail -1 | sed -E 's/.*generated, ([0-9,]+) distinct.*/\1/' | tr -d ',')"
  p="$(grep -E 'depth of the complete state graph search is' "$1" | tail -1 | sed -E 's/.* is ([0-9]+)\..*/\1/')"; echo "${g:--}/${d:--}/${p:--}"; }

one() { # kind name module cfg [patch] [expect]
  kind=$1; name=$2; mod=$3; cfg=$4; patchf=${5:--}; exp=${6:--}
  w="$(mktemp -d "${TMPDIR:-/tmp}/pr117.$name.XXXXXX")"
  case "$mod" in
    SiteAgreementU3) cp "$NP/spec/SiteAgreementU3.tla" "$w/"; cp "$NP/$cfg" "$w/c.cfg";;
    SideArm7bFC) cp "$HERE/SideArm7bFC.tla" "$PACK/spec/SideArm7b.tla" "$w/"; cp "$HERE/$cfg" "$w/c.cfg";;
    SideArm7b) cp "$PACK/spec/SideArm7b.tla" "$w/"; cp "$PACK/$cfg" "$w/c.cfg";;
  esac
  st=ok
  if [ "$patchf" != "-" ]; then
    case "$patchf" in pack:*) pf="$PACK/mutants/${patchf#pack:}";; *) pf="$HERE/mutants/$patchf";; esac
    patch -s -p1 -d "$w" <"$pf" >/dev/null 2>&1 || st=patchfail
  fi
  log="$OUT/logs/$name.log"
  if [ "$st" = ok ]; then tlc "$w" "$mod" c.cfg "$log"; else echo "patch failed" >"$log"; fi
  rm -rf "$w"
  read -r res viol <<<"$(verdict "$log")"
  printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' "$name" "$kind" "$res" "${viol:--}" "$(stats "$log")" "$(grep -c 'Finished in' "$log")" "$exp" "$st" >"$OUT/rows/$name.tsv"
}
export -f tlc verdict stats one

jobs=()
for c in "$HERE"/cfg/FC_*.cfg; do n="$(basename "$c" .cfg)"; jobs+=("row $n SideArm7bFC cfg/$n.cfg"); done
tail -n +2 "$HERE/mutants/mutants.tsv" | while IFS=$'\t' read -r name module patchf cfg cfgdir expinv meaning; do
  case "$cfgdir" in pack) cfgp="cfg/7b/$cfg.cfg";; fc) cfgp="cfg/$cfg.cfg";; sau) cfgp="../cfg/$cfg.cfg";; esac
  [ "$cfgdir" = sau ] && cfgp="cfg/$cfg.cfg"
  echo "mut $name $module $cfgp $patchf $expinv"
done > "$OUT/muts.txt"
printf '%s\n' "${jobs[@]}" "$(cat "$OUT/muts.txt")" | grep -v '^$' | xargs -P "$JOBS" -I{} bash -c 'set -f; read -r kind name mod cfg patchf exp <<<"{}"; one "$kind" "$name" "$mod" "$cfg" "${patchf:--}" "${exp:--}"'
printf 'name\tkind\tresult\tviolated\tgenerated/distinct/depth\tfinished\texpected_violation\tpatch\n' >"$OUT/summary.tsv"
cat "$OUT"/rows/*.tsv | sort >>"$OUT/summary.tsv"
cat "$OUT/summary.tsv"
