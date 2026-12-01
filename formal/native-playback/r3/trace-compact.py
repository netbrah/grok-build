#!/usr/bin/env python3
# usage: trace-compact.py <summary.tsv> <cfg-glob-substring>... ; prints compact shortest traces for V rows
import sys, re
KEEP = ["act","grp","waitingC","dur","pw","cl","dconv","stp","dstp","txt","unav","lr","reg","nc","sent","dup","wire","kfDrop","encDrop","ev","cstag","rd","rdup"]
rows = [l.split("\t") for l in open(sys.argv[1]) if l.strip()]
pats = sys.argv[2:]
for r in sorted(rows):
    if r[1] != "V" or (pats and not any(p in r[0] for p in pats)): continue
    print(f"=== {r[0]} (V {r[2]} {r[3]} {r[4]})")
    log = open(f"logs/{r[0]}.log").read()
    body = log.split("The behavior up to this point is:",1)[1]
    for st in re.split(r"\n(?=State \d+:)", body.strip()):
        m = re.match(r"State (\d+): <(\w+)", st)
        if not m: continue
        vals = dict(re.findall(r"/\\ (\w+) = (.*)", st))
        print(f"State {m.group(1)}: {m.group(2)} | " + " | ".join(f"{k} = {vals[k]}" for k in KEEP if k in vals))
