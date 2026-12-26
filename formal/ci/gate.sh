#!/usr/bin/env bash
# formal CI gate. One entrypoint for the formal checks under formal/.
#
#   formal/ci/gate.sh --tier fast|deep [--only tlc|kani|anchors] [--update-anchors]
#
# checks
#   kani     wake-count and live session kernel proofs and mutants      (formal/ci/kani.tsv)
#   tlc      TLC on manifest configs, P or V as expected                  (formal/ci/manifest.tsv)
#   mutants  every kani mutant and every TLC V (mutant/negative) cfg must be killed; a survivor
#            fails as "vacuous gate"                                      (rows of the two above)
#   anchors  cited code anchors still match the tree, else "re-review model X" (formal/ci/anchors.tsv)
# fast = tier fast rows; deep = all rows (fast + deep).
#
# env: JOBS (parallel tasks, default nproc/2), JAVA (default java),
#      TLA2TOOLS (tla2tools.jar; default formal/tools/tla2tools.jar if present),
#      TLC_HEAP (default 1500m), TLC_TIMEOUT / KANI_TIMEOUT seconds, OUT (default a temp dir).
# needs: bash, python3, git; java 11+ for tlc; cargo kani (kani-verifier 0.68.0) for kani.
# exit: 0 all pass, 1 any check failed, 2 usage or missing tool.
set -uo pipefail
ci=$(cd "$(dirname "$0")" && pwd); formal=$(cd "$ci/.." && pwd)
tier=; only=; upd=
while [ $# -gt 0 ]; do
  case $1 in
    --tier) [ $# -ge 2 ] || exit 2; tier=$2; shift 2 ;;
    --only) case ${2:-} in tlc|kani|anchors) ;; *) echo "expected --only tlc|kani|anchors" >&2; exit 2 ;; esac; only=$2; shift 2 ;;
    --update-anchors) upd=1; shift ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    *) echo "unknown arg $1" >&2; exit 2 ;;
  esac
done
if [ -n "$upd" ]; then exec python3 "$ci/anchors.py" update; fi
case $tier in fast|deep) ;; *) echo "usage: gate.sh --tier fast|deep [--only tlc|kani|anchors] [--update-anchors]" >&2; exit 2 ;; esac
want() { [ -z "$only" ] || [ "$only" = "$1" ]; }
export JAVA=${JAVA:-java}
if [ -z "${TLA2TOOLS:-}" ] && [ -f "$formal/tools/tla2tools.jar" ]; then TLA2TOOLS="$formal/tools/tla2tools.jar"; fi
export TLA2TOOLS=${TLA2TOOLS:-}
n=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 2); JOBS=${JOBS:-$(( n / 2 > 0 ? n / 2 : 1 ))}
[[ $JOBS =~ ^[1-9][0-9]*$ ]] || { echo "JOBS must be a positive integer" >&2; exit 2; }
OUT=${OUT:-$(mktemp -d)} || exit 1
mkdir -p "$OUT/r" "$OUT/logs" || exit 1
rm -f "$OUT"/r/*.tsv || exit 1
if want tlc; then
  [ -f "$TLA2TOOLS" ] || { echo "TLA2TOOLS not set and formal/tools/tla2tools.jar missing (TLC2 2026.11.19 rev bc1b506)" >&2; exit 2; }
  command -v "$JAVA" >/dev/null || { echo "java not found (set JAVA)" >&2; exit 2; }
fi
if want kani; then cargo kani --version >/dev/null 2>&1 || { echo "cargo kani not found: cargo install --locked kani-verifier@0.68.0 && cargo kani setup" >&2; exit 2; }; fi
start=$(date +%s)
# Validate the selected manifests before starting any workers.
python3 "$ci/checks.py" plan "$OUT" "$tier" "$only" || exit 1
failed=0
if [ -s "$OUT/tasks" ]; then
  # shellcheck disable=SC2016
  tr '\n' '\0' < "$OUT/tasks" | xargs -0 -P "$JOBS" -I{} bash -c 'IFS=$'"'"'\t'"'"' read -r -a a <<< "$1"; "$2/lib/one.sh" "$3" "${a[@]}"' _ {} "$ci" "$OUT" || failed=1
fi
if want anchors; then
  # Preserve every emitted line, including duplicates and malformed records.
  python3 "$ci/anchors.py" check > "$OUT/logs/anchors.tsv" || failed=1
fi
python3 "$ci/checks.py" verify "$OUT" "$tier" "$only" "$(( $(date +%s) - start ))" "$JOBS" || exit 1
exit "$failed"
