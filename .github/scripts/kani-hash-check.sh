#!/usr/bin/env bash
# Version, presence and hash check of the hash list for the cached kani install.
#
# usage: kani-hash-check.sh LIST FILE [FILE...]
#   LIST  sha256sum-format list written right after a fresh kani install
#   FILE  the files the list must cover, each exactly once
#
# The list must exist and be non-empty, have exactly one line per FILE, name
# each FILE exactly once, and pass `sha256sum -c --quiet --strict`. --strict
# matters: without it a malformed or truncated hash line is only a warning and
# sha256sum -c exits 0, so that file is never verified.
#
# Exit 0 when every rule holds, 1 otherwise. Prints one line per failed rule
# and, on success, "hash check: N files match".
#
# The workflow's "Check kani", "Record kani hashes after install" and
# "Negative test, truncated hash line" steps all call this script, so the
# negative test exercises the same code as the real check.
set -uo pipefail

if [ "$#" -lt 2 ]; then
  echo "usage: kani-hash-check.sh LIST FILE [FILE...]" >&2
  exit 2
fi
list=$1
shift
ok=true

if [ ! -s "$list" ]; then
  echo "missing hash list $list"
  ok=false
else
  [ "$(wc -l < "$list")" -eq "$#" ] || { echo "hash list does not have $# entries"; ok=false; }
  for f in "$@"; do
    awk -v f="$f" '$2 == f { n++ } END { exit n != 1 }' "$list" \
      || { echo "hash list does not name $f exactly once"; ok=false; }
  done
  if sha256sum -c --quiet --strict "$list"; then
    echo "hash check: $(wc -l < "$list") files match"
  else
    echo "hash check failed"
    ok=false
  fi
fi

[ "$ok" = true ]
