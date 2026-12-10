#!/usr/bin/env python3
"""BlobReopenImpl cfgs (grok-build#46 c4f9f88a vs BlobReopen DESIGN open, DIRONCE, fallback).
Each BR_open_d1_* row of gen-reopen-cfgs.py, re-run on BlobReopenImpl with the partial open
dir sync (PARTIAL) and the fd stamp (STAMPAT sync); _dir rows keep the base stamp point.
Writes cfg/BRI_*.cfg and reopen-impl-cfgs.txt."""
import os, re
os.chdir(os.path.dirname(os.path.abspath(__file__)))
rows = []
for f in sorted(os.listdir("cfg")):
    m = re.match(r"BR_open_d1_(.*)\.cfg$", f)
    if not m or m.group(1).startswith("refuse"):
        continue
    src = open(f"cfg/{f}").read()
    for tag, partial, at in [("", "TRUE", '"sync"'), ("_nopartial", "FALSE", '"sync"'), ("_dirstamp", "TRUE", '"dir"')]:
        name = f"BRI{tag}_{m.group(1)}"
        body = src.replace("CONSTANTS\n", f"CONSTANTS\n  PARTIAL = {partial}\n  STAMPAT = {at}\n", 1)
        body = body.replace("INIT Init\nNEXT Next\n", "SPECIFICATION SpecI\n")
        open(f"cfg/{name}.cfg", "w").write(body)
        rows.append(name)
w = open("cfg/BRI_noext_both__SAFE.cfg").read().replace("INVARIANTS TypeOK NoAckNonDurable NoAckForeign AckedDurable EntrySound", "INVARIANTS W_Partial")
open("cfg/BRI_noext__W_Partial.cfg", "w").write(w); rows.append("BRI_noext__W_Partial")
open("reopen-impl-cfgs.txt", "w").write("\n".join(rows) + "\n")
print(len(rows))
