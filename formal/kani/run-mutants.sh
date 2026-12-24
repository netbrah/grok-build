#!/bin/bash
# Run the wake-count matrix for K1..K7 or the registered live proof for a session mutant.
# Each mutant starts with the unmodified sources at BASE.
#
# usage (from formal/kani):  ./run-mutants.sh [K1 K2 ...]      default: K1..K7
# env: BASE commit that holds formal/kani (default HEAD)
# env: KANI_TIMEOUT seconds per harness run (default 600)
#
# needs: cargo kani (kani-verifier 0.68.0), git, rg
set -uo pipefail
here=$(cd "$(dirname "$0")" && pwd)
repo=$(git -C "$here" rev-parse --show-toplevel)
base=${BASE:-HEAD}
list=${@:-K1 K2 K3 K4 K5 K6 K7}
H="h1_n6 h1_n10 h2_recount_equals_records_for_any_prior_and_interleaving h2b_recount_after_a_consistent_prior h3_unreadable_log_keeps_prior h4_total_on_any_utf8"
scratch=$(mktemp -d) || exit 1
trap 'rm -rf "$scratch"' EXIT
sources=(formal/kani)
kernel=crates/codegen/xai-grok-session-kernel
if git -C "$repo" cat-file -e "$base:$kernel" 2>/dev/null; then
  sources+=(Cargo.toml Cargo.lock "$kernel")
fi

run() { # label harness
  local out rc v t
  out=$(cd "$scratch/formal/kani" && CARGO_TARGET_DIR="$scratch/target/$1" timeout "${KANI_TIMEOUT:-600}" cargo kani --harness "$2" 2>&1); rc=$?
  if rg -q 'error(\[|:)' <<< "$out" && ! rg -q 'VERIFICATION' <<< "$out"; then v=BUILD_ERROR
  elif rg -q 'VERIFICATION:- SUCCESSFUL' <<< "$out"; then v=PASS
  elif rg -q 'VERIFICATION:- FAILED' <<< "$out"; then
    if rg -qi 'out of memory' <<< "$out"; then v=OOM; else v=FAIL; fi
  else v="NORUN(rc=$rc)"; fi
  t=$(rg -m1 -o 'Verification Time: \S+' <<< "$out" | cut -d' ' -f3)
  printf '%s\t%s\t%s\t%s\n' "$1" "$2" "$v" "${t:-}"
}

printf 'mutant\tharness\tverdict\tkani_time_s\n'
for m in $list; do
  rm -rf "$scratch/formal/kani"
  git -C "$repo" archive "$base" "${sources[@]}" | tar -x -C "$scratch" || exit 1
  if [ -f "$scratch/Cargo.lock" ]; then cp "$scratch/Cargo.lock" "$scratch/formal/kani/"; fi
  (cd "$scratch" && GIT_CEILING_DIRECTORIES="$(dirname "$scratch")" git apply "$here/mutants/$m.patch") || { echo "$m	-	APPLY_ERROR	"; continue; }
  case "$m" in
    K[1-7]) for h in $H; do run "$m" "$h"; done ;;
    *)
      h=$(awk -F '\t' -v mutant="$m" '$3 == mutant {print $2}' "$here/../ci/kani.tsv")
      [ -n "$h" ] || { echo "No registered harness for $m" >&2; exit 1; }
      run "$m" "$h"
      ;;
  esac
done
