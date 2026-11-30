#!/usr/bin/env bash
# Compares logs/summary-*.tsv rows against spec/expect.tsv (name, pass|violated). Usage: ./check-expect.sh logs/summary-fc.tsv
cd "$(dirname "$0")"
awk -F'\t' 'NR==FNR{e[$1]=$2; next} ($1 in e){got=($3 ~ /No error/)?"pass":(($3 ~ /violated|is equal to FALSE/)?"violated":"error"); n++; if(got!=e[$1]){bad++; print "MISMATCH", $1, "expect", e[$1], "got", got}} END{printf "%d rows checked, %d mismatches\n", n, bad+0; exit bad>0}' spec/expect.tsv "$@"
