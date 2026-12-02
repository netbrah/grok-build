#!/usr/bin/env python3
"""Compare the Python trace evaluator with the pinned stored TLC verdicts."""
import argparse
import hashlib
import json
from pathlib import Path
import subprocess
import sys

sys.dont_write_bytecode = True
SKILL = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(SKILL / "vendor/checker"))
from native_model import evaluate

REF = "e35c0ef25ec9545ae3ad4cffc882530f9e72a606"
ROOT = "formal/native-playback"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repository", type=Path, default=Path("/Users/redacted.invalid/Projects/upstream/wt/grok-ship-native"))
    args = parser.parse_args()

    def show(path):
        return subprocess.check_output(["git", "-C", str(args.repository), "show", REF + ":" + path], timeout=15)

    model = show(ROOT + "/spec/NativePlayback.tla")
    if model != (SKILL / "vendor/spec/NativePlayback.tla").read_bytes():
        raise ValueError("stored controls and vendored model are not from the same model bytes")
    paths = subprocess.check_output(["git", "-C", str(args.repository), "ls-tree", "-r", "--name-only", REF, "--",
                                     ROOT + "/traces", ROOT + "/checker/mutants"], text=True, timeout=15).splitlines()
    traces = {}
    for path in paths:
        trace = json.loads(show(path))
        traces[(trace["id"], trace["kind"])] = trace
    log = show(ROOT + "/logs/conformance.tsv")
    rows = []
    for line in log.decode().splitlines():
        expected, identity, kind, mode, cut, _counts = line.split("\t")
        actual = evaluate(traces[(identity, kind)], mode, cut)
        rows.append({"id": identity, "kind": kind, "mode": mode, "cut": cut,
                     "expected": expected, "actual": actual["verdict"], "complete": actual["complete"]})
    success = len(rows) == 84 and all(row["complete"] and row["expected"] == row["actual"] for row in rows)
    print(json.dumps({"verdict": "VERIFIED" if success else "NOT VERIFIED", "source_commit": REF,
                      "source_log_sha256": hashlib.sha256(log).hexdigest(), "model_sha256": hashlib.sha256(model).hexdigest(),
                      "rows_compared": len(rows), "rows": rows, "TLC_rerun": False, "forwarded_POSTs": 0}, indent=2))
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
