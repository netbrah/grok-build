#!/usr/bin/env bash
# one gate task. usage: one.sh <out_dir> tlc <model> <cfg> <expect> <distinct>
#                       one.sh <out_dir> kani <id> <harness> <mutant|-> <expect>
# writes <out_dir>/r/<id>.tsv: check  verdict  detail  command
set -u
out=$1; kind=$2; shift 2
ci=$(cd "$(dirname "$0")/.." && pwd); kani="$ci/../kani"
emit() { printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$3" "$4" >> "$out/r/$5.tsv"; }
if [ "$kind" = tlc ]; then
  model=$1 cfg=$2 expect=$3 want=$4; name=$(basename "$cfg" .cfg); id="tlc.$model.$name"
  # Both paths must belong to a single suite. Never pick the first hit.
  matches=()
  for candidate in "$ci"/../*; do
    if [ -f "$candidate/spec/$model.tla" ] && [ -f "$candidate/$cfg" ]; then
      matches+=("$candidate")
    fi
  done
  if [ "${#matches[@]}" != 1 ]; then
    emit "tlc $model $cfg (expect $expect)" "FAIL expected one suite, found ${#matches[@]}" "-" "$0 $out tlc $*" "$id"
    exit 1
  fi
  suite=${matches[0]}
  suite_rel=$(basename "$suite")
  md=$(mktemp -d) || exit 1
  log="$out/logs/$id.log"
  cmd="cd formal/$suite_rel/spec && java -cp \$TLA2TOOLS tlc2.TLC -workers 1 -deadlock -noGenerateSpecTE -config ../$cfg $model.tla"
  ( cd "$suite/spec" && timeout "${TLC_TIMEOUT:-1800}" "$JAVA" -Xmx"${TLC_HEAP:-1500m}" -XX:+UseParallelGC -XX:ParallelGCThreads=1 \
      -cp "$TLA2TOOLS" tlc2.TLC -workers 1 -deadlock -noGenerateSpecTE -metadir "$md" -config "../$cfg" "$model.tla" ) > "$log" 2>&1
  rc=$?
  rm -rf "$md"
  if [ "$rc" = 0 ] && grep -q 'No error has been found' "$log"; then got=P
  elif [ "$rc" -lt 124 ] && grep -Eq 'is violated|was violated|is equal to FALSE|properties were violated' "$log"; then got=V
  else got=ERROR; fi
  g=$(grep -oE '^[0-9,]+ states generated' "$log" | tail -1 | grep -oE '^[0-9,]+' | tr -d ,)
  d=$(grep -oE '[0-9,]+ distinct states found' "$log" | tail -1 | grep -oE '^[0-9,]+' | tr -d ,)
  dp=$(grep -oE 'depth of the complete state graph search is [0-9]+' "$log" | grep -oE '[0-9]+$')
  [ -z "$dp" ] && dp=$(grep -oE '^[0-9]+: ' "$log" | tail -1 | tr -d ': ')
  det="$got ${g:-?}/${d:-?}/${dp:-?}"
  if [ "$got" != "$expect" ]; then
    if [ "$expect" = V ] && [ "$got" = P ]; then v="FAIL vacuous gate (mutant/negative cfg survived)"
    else v="FAIL expected $expect got $got"; fi
  elif [ "$got" = P ] && [ "$want" != - ] && [ "${d:-}" != "$want" ]; then v="FAIL model drift (distinct ${d:-?}, manifest $want)"
  else v=PASS; fi
  emit "tlc $model $cfg (expect $expect)" "$v" "$det" "$cmd" "$id"
elif [ "$kind" = kani ]; then
  id=$1 harness=$2 mutant=$3 expect=$4
  label="kani $id $harness"; [ "$mutant" != - ] && label="$label mutant $mutant"
  kernel=crates/codegen/xai-grok-session-kernel
  root=$(cd "$ci/../.." && pwd)
  cmd="cd formal/kani && cargo kani --harness $harness"
  w=$(mktemp -d) || exit 1
  trap 'rm -rf "$w"' EXIT
  set -o pipefail
  if ! (cd "$root" && tar -cf - Cargo.toml Cargo.lock formal/kani/{Cargo.toml,src,kernel} "$kernel"/{Cargo.toml,src}) | tar -xf - -C "$w" ||
     ! cp "$w/Cargo.lock" "$w/formal/kani/Cargo.lock"; then
    emit "$label" "FAIL sandbox staging" "-" "$cmd" "kani.$id"
    exit 1
  fi
  if [ "$mutant" != - ]; then
    cmd="git apply formal/kani/mutants/$mutant.patch && $cmd"
    # A TMPDIR under the checkout must not make git apply skip paths outside its prefix.
    (cd "$w" && GIT_CEILING_DIRECTORIES="$(dirname "$w")" git apply "$kani/mutants/$mutant.patch") || {
      emit "$label" "FAIL mutant patch does not apply" "-" "$cmd" "kani.$id"
      exit 1
    }
  fi
  log="$out/logs/kani-$id.log"
  ( cd "$w/formal/kani" && CARGO_TARGET_DIR="$w/target" timeout "${KANI_TIMEOUT:-900}" cargo kani --harness "$harness" ) > "$log" 2>&1
  rc=$?
  if [ "$rc" = 0 ] && grep -q '^VERIFICATION:- SUCCESSFUL' "$log" &&
     awk '/cover properties satisfied/ && $2 != $4 {exit 1}' "$log"; then got=VERIFIED
  elif [ "$rc" -lt 124 ] && grep -q '^VERIFICATION:- FAILED' "$log" && grep -q '^Failed Checks: assertion failed:' "$log" &&
       ! grep -qi "out of memory" "$log"; then got=CEX
  else got=ERROR; fi
  t=$(grep -oE 'Verification Time: [0-9.]+' "$log" | head -1 | grep -oE '[0-9.]+$')
  det="$got kani ${t:+$(printf '%.1f' "$t")s}"
  if [ "$got" = "$expect" ]; then v=PASS
  elif [ "$mutant" != - ] && [ "$got" = VERIFIED ]; then v="FAIL vacuous gate (mutant $mutant survived)"
  else v="FAIL expected $expect got $got"; fi
  emit "$label" "$v" "$det" "$cmd" "kani.$id"
else
  echo "unknown check $kind" >&2
  exit 2
fi
