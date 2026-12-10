#!/usr/bin/env bash
# expected traces vs 5b1fcd2d (perRow x each F2 policy) and vs ecdf54ad (constSelected);
# observed 11-25 traces vs ecdf54ad and 5b1fcd2d; every mutant against its own MODE/CUT.
cd "$(dirname "$0")/.."
c=checker/check_trace.py
{
for t in traces/*.expected.json; do
  for cut in demote leave refuse rewrite; do python3 $c "$t" perRow $cut; done
  python3 $c "$t" constSelected leave; python3 $c "$t" constInactive leave
done
for t in traces/*.observed-ecdf54ad.json; do
  python3 $c "$t" constSelected leave; python3 $c "$t" perRow demote; python3 $c "$t" constInactive leave
done
for m in checker/mutants/*.json; do
  python3 $c "$m" "$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['mode'])" "$m")" "$(python3 -c "import json,sys;print(json.load(open(sys.argv[1]))['cut'])" "$m")"
done
python3 $c checker/mutants/m4-sol-to-opus-mixed.json perRow leave   # control: leave accepts the mix
python3 $c checker/mutants/m6-opus-v2-mixed.json perRow leave       # control
} | tee logs/conformance.tsv
