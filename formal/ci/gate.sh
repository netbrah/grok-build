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
#   residual LRS_res_* manifest rows must expect V and carry the "residual pin" label (formal/ci/check-residual.py)
#   anchors  cited code anchors still match the tree, else "re-review model X" (formal/ci/anchors.tsv)
# fast = tier fast rows; deep = all rows (fast + deep).
#
# env: JOBS (parallel tasks, default nproc/2), JAVA (default java),
#      TLA2TOOLS (tla2tools.jar; default formal/tools/tla2tools.jar if present),
#      TLC_HEAP (default 1500m), TLC_TIMEOUT / KANI_TIMEOUT seconds, OUT (default a temp dir).
# needs: bash, python3, git; java 11+ for tlc; cargo kani (kani-verifier 0.68.0) for kani.
# exit: 0 all pass, 1 any check failed, 2 usage or missing tool.
set -u
ci=$(cd "$(dirname "$0")" && pwd); formal=$(cd "$ci/.." && pwd)
tier=; only=; upd=
while [ $# -gt 0 ]; do
  case $1 in
    --tier) tier=${2:-}; shift 2 ;;
    --only) only=${2:-}; shift 2 ;;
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
OUT=${OUT:-$(mktemp -d)}; mkdir -p "$OUT/r" "$OUT/logs"; rm -f "$OUT"/r/*.tsv
if want tlc; then
  [ -f "$TLA2TOOLS" ] || { echo "TLA2TOOLS not set and formal/tools/tla2tools.jar missing (TLC2 2026.11.19 rev bc1b506)" >&2; exit 2; }
  command -v "$JAVA" >/dev/null || { echo "java not found (set JAVA)" >&2; exit 2; }
fi
if want kani; then cargo kani --version >/dev/null 2>&1 || { echo "cargo kani not found: cargo install --locked kani-verifier@0.68.0 && cargo kani setup" >&2; exit 2; }; fi
start=$(date +%s)
tasks="$OUT/tasks"; : > "$tasks"
# longest first: kani rows, then tlc by manifest distinct (V rows last within a model)
if want kani; then
  awk -F'\t' -v t="$tier" 'NR>1 && ($5=="fast" || t=="deep") {print "kani\t" $1 "\t" $2 "\t" $3 "\t" $4}' "$ci/kani.tsv" >> "$tasks"
fi
if want tlc; then
  awk -F'\t' -v t="$tier" 'NR>1 && ($4=="fast" || t=="deep") {d=($5=="-")?0:$5; print d "\ttlc\t" $1 "\t" $2 "\t" $3 "\t" $5}' "$ci/manifest.tsv" \
    | sort -t$'\t' -k1,1nr | cut -f2- >> "$tasks"
fi
# shellcheck disable=SC2016
tr '\n' '\0' < "$tasks" | xargs -0 -P "$JOBS" -I{} bash -c 'IFS=$'"'"'\t'"'"' read -r -a a <<< "$1"; "$2/lib/one.sh" "$3" "${a[@]}"' _ {} "$ci" "$OUT"
if want tlc; then
  # residual-pin labels: LRS_res_* rows must expect V and carry the manifest label, and nothing else may
  if python3 "$ci/check-residual.py" "$ci/manifest.tsv" > "$OUT/logs/residual-check.log" 2>&1; then rv=PASS; else rv="FAIL $(grep -m1 '^FAIL' "$OUT/logs/residual-check.log")"; fi
  printf 'residual-check manifest\t%s\t%s\t%s\n' "$rv" "$(tail -1 "$OUT/logs/residual-check.log")" "formal/ci/check-residual.py" > "$OUT/r/residual-check.tsv"
fi
if want anchors; then
  python3 "$ci/anchors.py" check | while IFS=$'\t' read -r _ model loc v detail; do
    case $v in OK) vv=PASS ;; N/A) vv=N/A ;; *) vv="FAIL $detail" ;; esac
    k=$(printf "%s.%s" "$loc" "$model" | tr "/:" "__")
    printf 'anchor %s %s\t%s\t%s\t%s\n' "$model" "$loc" "$vv" "$detail" "formal/ci/anchors.py check" > "$OUT/r/anchor.$k.tsv"
  done
fi
python3 - "$OUT" "$tier" "$(( $(date +%s) - start ))" "$JOBS" <<'PY'
import glob, os, sys
out, tier, wall, jobs = sys.argv[1], sys.argv[2], sys.argv[3], sys.argv[4]
rows = []
for f in sorted(glob.glob(os.path.join(out, 'r', '*.tsv'))):
    for l in open(f):
        p = l.rstrip('\n').split('\t')
        if len(p) == 4:
            rows.append(p)
with open(os.path.join(out, 'tasks')) as tasks:
    expected_kani = sum(line.startswith('kani\t') for line in tasks)
if sum(r[0].startswith('kani ') for r in rows) != expected_kani:
    sys.exit('FAIL missing or duplicate Kani results')
order = lambda r: (0 if r[0].startswith('kani') else 1 if r[0].startswith('tlc') else 2, r[0])
rows.sort(key=order)
w = [max(len(r[i]) for r in rows + [['check', 'verdict', 'detail', 'command']]) for i in range(3)]
print(f"{'check':<{w[0]}}  {'verdict':<{w[1]}}  {'detail':<{w[2]}}  command")
for r in rows:
    print(f"{r[0]:<{w[0]}}  {r[1]:<{w[1]}}  {r[2]:<{w[2]}}  {r[3]}")
fail = [r for r in rows if r[1].startswith('FAIL')]
na = sum(1 for r in rows if r[1] == 'N/A')
kinds = {k: sum(1 for r in rows if r[0].startswith(k)) for k in ('kani', 'tlc', 'anchor')}
mut = [r for r in rows if 'mutant' in r[0] or '(expect V' in r[0]]
mk = sum(1 for r in mut if r[1] == 'PASS')
print(f"\ntier {tier}: {len(rows)} checks ({kinds['kani']} kani, {kinds['tlc']} tlc, {kinds['anchor']} anchors), "
      f"{len(fail)} failed, {na} anchors N/A; mutants killed {mk}/{len(mut)}; wall {wall}s, JOBS={jobs}")
print(f"logs: {out}/logs")
sys.exit(1 if fail or not rows else 0)
PY
