#!/usr/bin/env python3
"""Compress a TLC ReconcileReg counterexample to step labels plus key variables.
usage: trace-labels.py spec/ReconcileReg.tla LOG"""
import re, sys
spec = open(sys.argv[1]).read().split("\n")
log = open(sys.argv[2]).read()
KEYS = ("pc", "pend", "bg", "mbase", "nx", "cbase", "cx", "ckb", "mck", "rwk", "rwst", "ma", "fl",
        "cdv", "rph", "regok", "regfail", "lref")
def label(line, c0, c1):
    txt = spec[line - 1][c0 - 1:c1]
    m = re.search(r'Step\("([^"]+)"', txt)
    if m: return m.group(1)
    if 'Step("Rw:"' in txt: return "Rw"
    if 'TEST # "none" /\\ pc' in txt or "SkipR" in txt: return "Skip"
    return txt.strip()[:24] or "?"
out, prev = [], {}
for blk in re.split(r"\nState (?=\d+: )", log)[1:]:
    head, _, body = blk.partition("\n")
    m = re.search(r"line (\d+), col (\d+) to line \d+, col (\d+)", head)
    lab = "Init" if "Initial predicate" in head else ("Stutter" if "Stuttering" in head else
          (label(int(m.group(1)), int(m.group(2)), int(m.group(3))) if m else head.split(":")[1].strip()[:20]))
    vals = dict(re.findall(r"/\\ (\w+) = (\S+)", body))
    if lab in ("Rw", "Rw:") and "rwk" in vals: lab = "Rw:" + vals["rwk"].strip('"')
    diff = {k: v.strip('"') for k, v in vals.items() if k in KEYS and prev.get(k) != v}
    if lab == "Init": diff = {}
    prev.update(vals)
    out.append(lab + (" {" + ",".join(f"{k}={v}" for k, v in diff.items()) + "}" if diff else ""))
loop = re.search(r"Back to state (\d+)", log)
print(" -> ".join(out) + (f" (loop back to {loop.group(1)})" if loop else ""))
