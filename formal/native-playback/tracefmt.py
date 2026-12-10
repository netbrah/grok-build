#!/usr/bin/env python3
"""tracefmt.py LOG... : print the TLC counterexample as 'N action: changed vars' (state 1 in full)."""
import re, sys
def parse(path):
    t = open(path, errors="replace").read()
    i = t.find("behavior up to this point")
    if i < 0: return None
    states = []; cur = None; var = None
    for line in t[i:].splitlines():
        m = re.match(r"State (\d+): <(.*?)( line \d+.*|)>$", line)
        if m:
            cur = {"n": int(m.group(1)), "act": m.group(2).strip(), "v": {}}; states.append(cur); var = None; continue
        m = re.match(r"/\\ (\w+) = (.*)$", line)
        if m and cur is not None:
            var = m.group(1); cur["v"][var] = m.group(2); continue
        if cur is not None and var and line.strip() and not line.startswith(("Error", "The ", "Finished", "Trace", "Model", "[", "States", "End")) and re.match(r"\s", line):
            cur["v"][var] += " " + line.strip()
    return states
for p in sys.argv[1:]:
    s = parse(p)
    name = p.rsplit("/", 1)[-1][:-4]
    if not s: print(f"{name}: no trace"); continue
    print(f"{name} (length {len(s)})")
    prev = {}
    for st in s:
        ch = {k: v for k, v in st["v"].items() if prev.get(k) != v} if prev else st["v"]
        print(f"  {st['n']} {st['act']}: " + "; ".join(f"{k}={v}" for k, v in ch.items()))
        prev = st["v"]
