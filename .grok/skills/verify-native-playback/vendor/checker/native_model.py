"""Observable quotient of NativePlayback.tla, with split history and side calls off."""
import itertools
import json
from pathlib import Path
import sys
from typing import NamedTuple

ROWS = tuple(itertools.product(("msgs", "resp", "cc"), (False, True)))
MODES = {"constInactive", "constSelected", "perRow"}
CUTS = {"leave", "rewrite", "refuse", "demote"}
UNKNOWN = {"UNKNOWN", "any"}
FIELDS = {"b": {"msgs", "resp", "cc"}, "sst": {"T", "F"},
          "out": {"ok", "refused_wire_staged", "refused_plan", "refused_cutover"},
          "mode": {"Selected", "Inactive"}, "raw": {"T", "F"}, "d2": {"T", "F"},
          "searchable": {"T", "F"}, "searched": {"T", "F"}}


class State(NamedTuple):
    row: tuple
    history: frozenset


def bit(value):
    return "T" if value else "F"


def matches(step, values):
    return all(value in UNKNOWN or value == values[key]
               for key, value in step.items() if key in values)


def turn(state, searchable, searched, bad, plan_ref, mode, cut):
    backend, sst = state.row
    history = state.history
    selected = mode == "constSelected" or (mode == "perRow" and backend == "msgs" and sst and searchable)
    blocking = bool(history & {"cli", "srvBad"})
    active = selected and not (cut == "demote" and blocking)
    replay = "Selected" if active else "Inactive"
    kind = ("srvBad" if bad else "srv") if backend == "msgs" else "cli"
    grow = {kind} if searched and sst and searchable and backend in {"msgs", "resp"} else set()
    outcome = "ok"
    if active and mode == "constSelected" and backend != "msgs":
        outcome = "refused_wire_staged"
    elif active and mode == "constSelected" and sst and plan_ref:
        outcome = "refused_plan"
    elif active and cut == "refuse" and blocking:
        outcome = "refused_cutover"
    if outcome != "ok":
        raw, d2, next_history = False, False, history
    else:
        encoded = (history - {"cli"}) | {"minted"} if active and cut == "rewrite" and "cli" in history else history
        raw = active and bool(encoded & {"srv", "minted"})
        d2 = "cli" in encoded if active else bool(encoded)
        next_history = frozenset(encoded | grow)
    values = {"b": backend, "sst": bit(sst), "out": outcome, "mode": replay,
              "raw": bit(raw), "d2": bit(d2), "searched": bit(searched), "searchable": bit(searchable)}
    return State(state.row, next_history), values


def evaluate(trace, mode, cut):
    if mode not in MODES or cut not in CUTS:
        raise ValueError("unsupported model configuration")
    steps = trace["steps"]
    if not isinstance(trace["id"], str) or not trace["id"] or not isinstance(steps, list) or not steps:
        raise ValueError("a named nonempty trace is required")
    if len(steps) > 10000:
        raise ValueError("trace exceeds the bounded evaluator limit")
    for step in steps:
        if not isinstance(step, dict) or step.get("op") not in {"turn", "switch"}:
            raise ValueError("only the checker's Turn and Switch operations are supported")
        for key, allowed in FIELDS.items():
            if key in step and (not isinstance(step[key], str) or step[key] not in allowed | UNKNOWN):
                raise ValueError("invalid observable " + key)
    frontier = {State(row, frozenset()) for row in ROWS}
    visited = len(frontier)
    matched = 0
    for step in steps:
        next_frontier = set()
        for state in frontier:
            if step["op"] == "switch":
                for row in ROWS:
                    if row != state.row and matches(step, {"b": row[0], "sst": bit(row[1])}):
                        next_frontier.add(State(row, state.history))
            elif matches(step, {"b": state.row[0], "sst": bit(state.row[1])}):
                for params in itertools.product((False, True), repeat=4):
                    candidate, values = turn(state, *params, mode, cut)
                    if matches(step, values):
                        next_frontier.add(candidate)
        frontier = next_frontier
        visited += len(frontier)
        if not frontier:
            break
        matched += 1
    return {"verdict": "PASS" if matched == len(steps) else "FAIL", "complete": True,
            "id": trace["id"], "kind": trace.get("kind", ""), "mode": mode, "cut": cut,
            "steps": len(steps), "matched_steps": matched, "quotient_states": visited,
            "engine": "python-NativePlayback", "history_model": "split", "side_arm": "off"}


def main():
    try:
        trace = json.load(sys.stdin) if sys.argv[1] == "-" else json.loads(Path(sys.argv[1]).read_text())
        print(json.dumps(evaluate(trace, sys.argv[2], sys.argv[3])))
        return 0
    except (OSError, ValueError, KeyError, TypeError, IndexError) as error:
        print(json.dumps({"verdict": "ERROR", "complete": False, "error_category": type(error).__name__}))
        return 2
