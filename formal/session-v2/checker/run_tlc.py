"""Run each TLC config in isolation and require its exact matrix verdict."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import sys
import tempfile
import time

from matrix import ROOT, read_matrix


STATS = re.compile(
    r"^([\d,]+) states generated, ([\d,]+) distinct states found, "
    r"([\d,]+) states left on queue\.$", re.MULTILINE
)
SUCCESS = "Model checking completed. No error has been found."


def witness(trace, model):
    """Check the complete path in TLC's -dumpTrace json output."""
    example = trace["counterexample"]
    states, edges = example["state"], example["action"]
    if not edges or len(states) != len(edges) + 1 or not trace["vars"]:
        raise ValueError("empty or truncated counterexample")
    for i, (number, state) in enumerate(states, 1):
        if number != i or set(state) != set(trace["vars"]):
            raise ValueError(f"invalid state {i}")
    names = []
    for i, (src, action, dst) in enumerate(edges):
        if src != states[i] or dst != states[i+1]:
            raise ValueError(f"disconnected transition {i+1}")
        if action["location"]["module"] != model or not action["name"]:
            raise ValueError(f"wrong module or missing action at {i+1}")
        names.append(action["name"])
    return names


def verify(row, code, log, trace):
    stats = STATS.findall(log)
    if len(stats) != 1 or re.search(r"\bFAIL\b", log):
        raise ValueError("missing, ambiguous or failed TLC output")
    generated, distinct, queued = (int(n.replace(",", "")) for n in stats[0])
    if not 0 < distinct <= generated:
        raise ValueError("invalid TLC counts")
    errors = [line for line in log.splitlines() if line.startswith("Error:")]
    if row.expect == "PASS":
        if code or errors or log.count(SUCCESS) != 1 or queued or trace is not None:
            raise ValueError(f"incomplete model check (exit {code}) {errors}")
        if distinct != int(row.distinct):
            raise ValueError(f"expected {row.distinct} distinct states, got {distinct}")
        return distinct, []
    expected = [f"Error: Invariant {row.invariant} is violated.",
                "Error: The behavior up to this point is:"]
    if row.expect != "VIOLATION" or code != 12 or errors != expected or SUCCESS in log:
        raise ValueError(f"expected {row.invariant}, got exit {code} {errors}")
    if trace is None:
        raise ValueError("no counterexample")
    return distinct, witness(trace, row.model)


def run(row, command, out):
    name = Path(row.case).stem
    path = out / f"{name}.json"
    args = command + ["-metadir", str(out / name), "-dumpTrace", "json", str(path),
                      "-config", f"../cfg/{row.case}", f"{row.model}.tla"]
    start = time.perf_counter()
    proc = subprocess.run(args, cwd=ROOT / "spec", stdout=subprocess.PIPE,
                          stderr=subprocess.STDOUT, text=True)
    elapsed = time.perf_counter() - start
    (out / f"{name}.log").write_text(proc.stdout)
    trace = json.loads(path.read_text()) if path.exists() else None
    distinct, actions = verify(row, proc.returncode, proc.stdout, trace)
    result = f"KILLED\t{row.invariant}\t{' -> '.join(actions)}" if actions else "PASS\t-\t-"
    print(f"{name}\t{distinct}\t{elapsed:.3f}\t{result}", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("java")
    parser.add_argument("jar", type=Path)
    parser.add_argument("--out", type=Path, help="new directory for logs and counterexamples")
    args = parser.parse_args()
    cases = [row for row in read_matrix() if row.case.endswith(".cfg")]
    command = [args.java, "-Xmx1500m", "-XX:+UseParallelGC", "-cp", str(args.jar.resolve()),
               "tlc2.TLC", "-workers", "1", "-fp", "0", "-noGenerateSpecTE"]
    with tempfile.TemporaryDirectory() as temp:
        out = Path(temp)
        if args.out:
            out = args.out.resolve()
            out.mkdir(parents=True)
        print("config\tdistinct\tseconds\tverdict\tinvariant\twitness", flush=True)
        for row in cases:
            try:
                run(row, command, out)
            except (ValueError, TypeError, KeyError, OSError) as exc:
                print(f"FAIL {row.case} {exc}", file=sys.stderr)
                log = out / Path(row.case).with_suffix(".log")
                if log.exists():
                    print(log.read_text()[-2000:], file=sys.stderr)
                return 1
    bases = sum(row.expect == "PASS" for row in cases)
    print(f"PASS {bases} models, {len(cases) - bases} mutants killed")
    return 0


if __name__ == "__main__":
    sys.exit(main())
