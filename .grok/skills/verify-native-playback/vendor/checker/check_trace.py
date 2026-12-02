#!/usr/bin/env python3
"""Trace conformance against NativePlayback.tla's transition relation (TLC).

usage: check_trace.py <trace.json> MODE CUT
Builds TR_<name>.tla (EXTENDS NativePlayback) whose Next follows the trace step
by step through the model's own Turn / Switch actions, constrained by each
step's observables. Invariant TraceNotAccepted == k < Len(Trace):
  violated   -> some behaviour of the model produces the whole trace -> PASS
  not violated -> no behaviour does                                    -> FAIL
Prints: PASS|FAIL <trace> MODE CUT gen/distinct/depth
"""
import json, os, re, subprocess, sys, tempfile, shutil
HERE = os.path.dirname(os.path.abspath(__file__)); SPEC = os.path.join(HERE, "..", "spec")
JAR = os.environ.get("TLA2TOOLS", "/workspace/harness-lab/tools/tla2tools.jar")
def lit(s):
    f = lambda k, d="any": '"%s"' % (d if s.get(k, d) == "UNKNOWN" else s.get(k, d))
    return "[op |-> %s, b |-> %s, sst |-> %s, out |-> %s, mode |-> %s, raw |-> %s, d2 |-> %s]" % (
        f("op"), f("b"), f("sst"), f("out"), f("mode"), f("raw"), f("d2"))
def main():
    tr = json.load(open(sys.argv[1])); mode, cut = sys.argv[2], sys.argv[3]
    name = "TR_" + re.sub(r"[^A-Za-z0-9]", "_", tr["id"])
    turns = sum(1 for s in tr["steps"] if s["op"] == "turn")
    d = tempfile.mkdtemp(prefix="np-trace-")
    for f in os.listdir(SPEC):
        if f.endswith(".tla"): shutil.copy(os.path.join(SPEC, f), d)
    open(os.path.join(d, name + ".tla"), "w").write(f"""---- MODULE {name} ----
EXTENDS NativePlayback, Sequences
VARIABLE k
Trace == << {", ".join(lit(s) for s in tr["steps"])} >>
M(r, s) == (s.b = "any" \\/ r.b = s.b) /\\ (s.sst = "any" \\/ r.sst = (s.sst = "T"))
B(x, s) == s = "any" \\/ x = (s = "T")
TInit == Init /\\ k = 0
TNext == /\\ k < Len(Trace) /\\ k' = k + 1
         /\\ LET s == Trace[k + 1] IN
            IF s.op = "switch" THEN Switch /\\ M(row', s)
            ELSE /\\ M(row, s) /\\ Turn
                 /\\ (s.out = "any" \\/ lastOut' = s.out) /\\ (s.mode = "any" \\/ lastMode' = s.mode)
                 /\\ B(send'.raw, s.raw) /\\ B(send'.d2, s.d2)
TraceNotAccepted == k < Len(Trace)
====
""")
    open(os.path.join(d, name + ".cfg"), "w").write(f"""CONSTANTS
  MODE = "{mode}"
  CUT = "{cut}"
  HISTMODEL = "split"
  SIDEARM = "off"
  INACTIVE_PROJECT = TRUE
  COMPACT_DROPS_CLI = TRUE
  MaxTurns = {max(turns, 1)}
INIT TInit
NEXT TNext
INVARIANT TraceNotAccepted
CHECK_DEADLOCK FALSE
""")
    p = subprocess.run(["java", "-XX:+UseParallelGC", "-cp", JAR, "tlc2.TLC", "-deadlock", "-workers", "1",
                        "-noGenerateSpecTE", "-metadir", os.path.join(d, "meta"), "-config", name + ".cfg", name + ".tla"],
                       cwd=d, capture_output=True, text=True)
    o = p.stdout
    g = re.findall(r"^([0-9,]+) states generated", o, re.M); di = re.findall(r"([0-9,]+) distinct states found", o)
    dp = re.findall(r"depth of the complete state graph search is ([0-9]+)", o)
    if "TraceNotAccepted is violated" in o: verdict = "PASS"
    elif "No error has been found" in o: verdict = "FAIL"
    else: verdict = "ERROR"; sys.stderr.write(o[-3000:])
    print(f"{verdict}\t{tr['id']}\t{tr.get('kind','')}\t{mode}\t{cut}\t{(g or ['?'])[-1]}/{(di or ['?'])[-1]}/{(dp or ['?'])[-1]}")
    shutil.rmtree(d, ignore_errors=True)
    sys.exit(0 if verdict != "ERROR" else 2)
if __name__ == "__main__":
    if len(sys.argv) == 5 and sys.argv[4] == "--python":
        from native_model import main as python_main
        raise SystemExit(python_main())
    main()
