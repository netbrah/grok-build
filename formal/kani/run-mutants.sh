#!/bin/bash
# Apply each kernel mutant (mutants/K1..K7.patch) to a scratch copy of formal/kani/, run the
# kani harnesses, and report which harnesses kill it. The checked-in tree is never modified.
#
# usage (from formal/kani):  ./run-mutants.sh [K1 K2 ...]      default: K1..K7
# env: BASE commit that holds formal/kani (default HEAD)
# env: KANI_TIMEOUT seconds per harness run (default 600)
#
# needs: cargo kani (kani-verifier 0.68.0), git, python3
set -u
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
base=${BASE:-HEAD}
list=${@:-K1 K2 K3 K4 K5 K6 K7}
H="h1_n6 h1_n10 h2_recount_equals_records_for_any_prior_and_interleaving h2b_recount_after_a_consistent_prior h3_unreadable_log_keeps_prior h4_total_on_any_utf8"
scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
kernel=crates/codegen/xai-grok-session-kernel
if git -C "$repo" cat-file -e "$base:$kernel" 2>/dev/null; then
  git -C "$repo" archive "$base" Cargo.toml Cargo.lock "$kernel" | tar -x -C "$scratch" || exit 1
fi

run() { # label harness
  local out rc v t
  out=$(cd "$scratch/formal/kani" && timeout "${KANI_TIMEOUT:-600}" cargo kani --harness "$2" 2>&1); rc=$?
  if echo "$out" | rg -q 'error(\[|:)' && ! echo "$out" | rg -q 'VERIFICATION'; then v=BUILD_ERROR
  elif echo "$out" | rg -q 'VERIFICATION:- SUCCESSFUL'; then v=PASS
  elif echo "$out" | rg -q 'VERIFICATION:- FAILED'; then
    if echo "$out" | rg -q 'out of memory|Out of memory'; then v=OOM; else v=FAIL; fi
  else v="NORUN(rc=$rc)"; fi
  t=$(echo "$out" | rg -o 'Verification Time: \S+' | head -1 | cut -d' ' -f3)
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$v" "${t:-}"
}

printf 'mutant\tharness\tverdict\tkani_time_s\n'
for m in $list; do
  rm -rf "$scratch/formal/kani"
  git -C "$repo" archive "$base" formal/kani | tar -x -C "$scratch"
  if [ -f "$scratch/Cargo.lock" ]; then cp "$scratch/Cargo.lock" "$scratch/formal/kani/"; fi
  (cd "$scratch" && GIT_CEILING_DIRECTORIES="$(dirname "$scratch")" git apply "$here/mutants/$m.patch") || { echo "$m	-	APPLY_ERROR	"; continue; }
  for h in $H; do run "$m" "$h"; done
done
