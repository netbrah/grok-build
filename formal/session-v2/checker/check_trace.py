"""Check observable session-v2 events, or compare fixtures to verdicts.tsv."""

import argparse
import json
from pathlib import Path
import sys

from common import Violation, fields
from compaction import compaction
from journal import journal
from matrix import ROOT, read_matrix
from pairing import pairing
from replay import replay
from step_execution import step_execution
from subagent_topology import subagent_topology


CHECKS = {"JournalAtomicity": journal, "CompactionV2": compaction,
          "BindingReplay": replay, "ToolSchemaPairing": pairing,
          "StepExecution": step_execution, "SubagentTopology": subagent_topology}


def check(path, model=None):
    name, events = fields(json.loads(path.read_text()), "model", "events")
    if name not in CHECKS or (model and name != model) or not isinstance(events, list) or not events:
        raise ValueError("unknown model, wrong model or empty trace")
    stream = iter(events)
    try:
        CHECKS[name](stream)
    except Violation as exc:
        if list(stream):
            raise ValueError("events after first violation") from exc
        return str(exc)
    return "-"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--matrix", action="store_true", help="verify every registered trace")
    parser.add_argument("traces", type=Path, nargs="*")
    args = parser.parse_args()
    if args.matrix == bool(args.traces):
        parser.error("supply either --matrix or trace files")
    try:
        if args.matrix:
            cases = [(ROOT / "checker" / "traces" / row.case, row.model, row.invariant)
                     for row in read_matrix() if row.case.endswith(".json")]
        else:
            cases = [(path, None, "-") for path in args.traces]
    except (ValueError, OSError) as exc:
        print(f"FAIL matrix {exc}", file=sys.stderr)
        return 1
    failed = 0
    for path, model, expected in cases:
        try:
            actual = check(path, model)
            if actual != expected:
                raise ValueError(f"expected {expected}, got {actual}")
        except (ValueError, KeyError, TypeError, OSError) as exc:
            print(f"FAIL {path.name} {exc}", file=sys.stderr)
            failed += 1
    if failed:
        return 1
    print(f"PASS {len(cases)} traces")
    return 0


if __name__ == "__main__":
    sys.exit(main())
