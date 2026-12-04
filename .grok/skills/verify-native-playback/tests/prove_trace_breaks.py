#!/usr/bin/env python3
"""Rerun the six C4-trace breaks without modifying the saved evidence."""
import argparse
import copy
import json
from pathlib import Path
import sys

sys.dont_write_bytecode = True
from test_trace import synthetic, v
from trace_adapter import adapt_run, value_hash


def duplicate_result(trace):
    ids = next(row["ids"] for row in reversed(trace["observations"]["results"]) if row["ids"])
    ids.append(ids[0])


def scenarios(captured):
    cancel = synthetic("synthetic-Cancel")
    cancel["observations"]["states"] = [{"action": "Cancel", "grp": "abandoned", "term": "cancelled", "waiting": []}]
    clear = synthetic("synthetic-MidSwitch-Send-wf")
    clear["observations"]["actions"] = [{"action": "MidSwitch", "target": "target-1", "pending": True},
                                         {"action": "Send", "target": "target-1", "outcome": "wf", "pending": True}]
    target = synthetic("synthetic-MidSwitch-MidSwitch-Send")
    target["observations"]["actions"] = [{"action": "MidSwitch", "target": "target-1", "pending": True},
                                          {"action": "MidSwitch", "target": "target-2", "pending": True},
                                          {"action": "Send", "target": "target-2", "outcome": "ok", "pending": False}]
    signed = synthetic("synthetic-Send-signed-thinking")
    signed["steps"].append({"op": "turn", "b": "msgs", "sst": "T", "out": "ok", "mode": "Selected",
                            "raw": "T", "d2": "F", "searched": "F"})
    sha = value_hash("synthetic-signature-not-a-cryptographic-proof")
    signed["observations"]["protected"] = [{"field": "signature", "expected": sha, "actual": sha,
                                            "context": "same-model", "source": "synthetic", "request": "synthetic"}]
    return [
        ("missing abandonment", cancel, lambda t: t["observations"]["states"][0].update(grp="live")),
        ("early marker clear", clear, lambda t: t["observations"]["actions"][1].update(pending=False)),
        ("wrong switch target", target, lambda t: t["observations"]["actions"][2].update(target="target-1")),
        ("dropped signature", signed, lambda t: t["observations"]["protected"][0].update(actual=None)),
        ("duplicate tool result", captured, duplicate_result),
        ("missing native blob", captured, lambda t: t["observations"]["blobs"][0].update(present=False)),
    ]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run", nargs="+", type=Path)
    args = parser.parse_args()
    runs = []
    for run in args.run:
        bundle = adapt_run(run)
        full_baseline = v.trace_check(run)
        session = next((t for t in bundle["traces"] if t["id"] == "k5s6-native-opus-2turn-v2"), None)
        captured = session if session and session.get("verdict") != "UNKNOWN" else None
        results = []
        for name, trace, change in scenarios(captured):
            reason = None
            if trace is None:
                reason = session["reason"] if session else "captured session is not in the roster"
            elif name == "duplicate tool result" and not any(row["ids"] for row in trace["observations"]["results"]):
                reason = "no captured tool result IDs"
            elif name == "missing native blob" and not trace["observations"]["blobs"]:
                reason = "no captured native blob references"
            if reason:
                results.append({"break": name, "kind": "captured", "baseline": "UNKNOWN",
                                "broken": "UNKNOWN", "restored": "UNKNOWN", "reason": reason})
                continue
            original = copy.deepcopy(trace)
            broken = copy.deepcopy(trace)
            mode = "constInactive" if trace["kind"] == "captured" else "perRow"
            baseline = v.trace_verdict(original, mode=mode)
            change(broken)
            failed = v.trace_verdict(broken, mode=mode)
            restored = v.trace_verdict(original, mode=mode)
            results.append({"break": name, "kind": trace["kind"], "trace_sha256": value_hash(original),
                            "baseline": baseline["verdict"], "broken": failed["verdict"], "restored": restored["verdict"],
                            "broken_checker": failed.get("checker", {}).get("receipt", {}),
                            "broken_checker_exit": failed.get("checker", {}).get("exit_code"),
                            "violations": [item["property"] for item in failed.get("invariants", {}).get("violations", [])]})
        holds = full_baseline["verdict"] == v.VERIFIED and all(
            row["baseline"] == row["restored"] == v.VERIFIED and row["broken"] == v.NOT_VERIFIED for row in results)
        runs.append({"evidence": bundle["evidence"], "identity": bundle["identity"], "summary_sha256": bundle["summary_sha256"],
                     "C4_baseline": full_baseline["verdict"], "breaks": results, "holds": holds})
    success = bool(runs) and all(run["holds"] for run in runs)
    print(json.dumps({"verdict": "VERIFIED" if success else "NOT VERIFIED", "runs": runs, "forwarded_POSTs": 0}, indent=2))
    return 0 if success else 1


if __name__ == "__main__":
    raise SystemExit(main())
