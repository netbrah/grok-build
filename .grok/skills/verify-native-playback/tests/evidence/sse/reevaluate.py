#!/usr/bin/env python3
"""Regrade saved evidence without changing the run or opening a socket."""
import argparse
import json
from pathlib import Path
import socket
import sys
from unittest.mock import patch

SKILL = Path(__file__).resolve().parents[3]
sys.dont_write_bytecode = True
sys.path[:0] = [str(SKILL / "helpers"), str(SKILL / "scripts")]
import verify as v
from common import digest, read_json


def evaluate(run):
    summary = read_json(run / "summary.json")
    state = read_json(run / "state.json")
    state["evidence"] = str(run)
    row = state["environment"]["roles"]["messages_search"]
    case = read_json(run / "roster.json")["cases"]
    selector = next(item for item in case if item["id"].lower() == v.SELECTOR_CASE)
    if digest(selector["file"]) != selector["sha256"]:
        raise ValueError("selector case differs from the saved roster")
    prompt = read_json(selector["file"])["steps"][1]["prompt"]
    observation = v.native_observation(run / "redteam" / v.SELECTOR_CASE, row, prompt)
    c1 = v.doctor_verdict(state, summary["source_commit"], observation, read_json(run / "doctor.json"))
    c10 = v.regression_verdict(run / "redteam", [name.upper() for name in v.ROSTER],
                               read_json(run / "redteam/run-verdict.json")["exit_code"])
    return {"evidence": str(run), "C1": c1, "C10": c10, "C4-trace": v.trace_check(run), "forwarded_POSTs": 0}


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("run", type=Path)
    parser.add_argument("--trace-only", action="store_true")
    args = parser.parse_args()
    with patch.object(socket.socket, "connect", side_effect=AssertionError("offline only")):
        receipt = v.trace_check(args.run) if args.trace_only else evaluate(args.run)
    print(json.dumps(receipt))


if __name__ == "__main__":
    main()
