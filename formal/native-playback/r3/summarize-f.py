#!/usr/bin/env python3
# per-row summary of logs/summary-r3F.tsv: passing safety (gen/distinct/depth), violations, reachable witnesses
import collections, sys
rows = [l.rstrip("\n").split("\t") for l in open(sys.argv[1] if len(sys.argv) > 1 else "logs/summary-r3F.tsv")]
g = collections.OrderedDict()
for r in sorted(rows):
    name, inv = r[0].split("__")
    g.setdefault(name, []).append((inv, r[1], f"{r[2]}/{r[3]}/{r[4]}"))
for name, v in g.items():
    P = [x for x in v if x[1] == "P" and not x[0].startswith("W_")]
    pc = ",".join(sorted(set(x[2] for x in P)))
    V = [f"{x[0]} {x[2]}" for x in v if x[1] == "V" and not x[0].startswith("W_")]
    W = [x[0][4:] for x in v if x[0].startswith("W_") and x[1] == "V"]
    print(f"{name}: P{len(P)}/{len(P)+len(V)} {pc} | V: {'; '.join(V) or '-'} | wits: {','.join(W)}")
