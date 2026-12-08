#!/usr/bin/env python3
"""StripRouteAck cfgs (ef8ae584a): PLAIN stalehead, the settle writers (strip, switch, both),
ACKMODE staged x BACKUP none|settle (BKFAIL 0|1) x ABORT x PDEP none, plus PDEP actor (ABORT 0,
BACKUP none) and an ACKMODE atomic regression slice; x BOOTFAIL x STALE x UNANCH x RAW x WFAIL x
MaxRO. Rows: safety, outcome (NoStaleStrip), liveness with WFAIL = 0."""
import itertools, os
here = os.path.dirname(os.path.abspath(__file__))
cfgdir = os.path.join(here, "cfg"); os.makedirs(cfgdir, exist_ok=True)
INV = ["TypeOK", "NoNewWedge", "NoUnguardedUnderCompound", "NoLostUpdate", "MemChatAgree", "PinSound",
       "NoWaitIndet", "BackupBeforeApplied", "BackupPreStrip"]
PROP = ["RewriteLandsUnlessIndet", "StripLands", "SwitchLands", "WaitEnds", "ReplyAnswered"]
PAIRS = [("settle", "off"), ("off", "settle"), ("settle", "settle")]
VAR = [("staged", "none", 0, ab, "none") for ab in (0, 1)] + \
      [("staged", "settle", bk, ab, "none") for bk in (0, 1) for ab in (0, 1)] + \
      [("staged", "none", 0, 0, "actor"), ("atomic", "none", 0, 0, "none")]
b = lambda x: str(bool(x)).upper()
rows = []
for (am, bu, bkf, ab, pd), (sm, wm), bf, st, ua, rw, wf, ro in itertools.product(
        VAR, PAIRS, [0, 1], [0, 1], [0, 1], [0, 1], [0, 1], [0, 1]):
    tag = (f"SRA_{am}_bk{bu}{bkf}_ab{ab}_p{pd}_s{sm}_w{wm}_bf{bf}_st{st}_ua{ua}_raw{rw}_wf{wf}_ro{ro}")
    c = (f"CONSTANTS\n PLAIN = \"stalehead\"\n SMODE = \"{sm}\"\n WMODE = \"{wm}\"\n BOOTFAIL = {b(bf)}\n"
         f" STALE = {b(st)}\n UNANCH = {b(ua)}\n RAW = {b(rw)}\n WFAIL = {b(wf)}\n MaxRO = {ro}\n"
         f" MaxCrash = 1\n MaxTry = 2\n MaxW = 2\n ACKMODE = \"{am}\"\n BACKUP = \"{bu}\"\n"
         f" BKFAIL = {b(bkf)}\n ABORT = {b(ab)}\n PDEP = \"{pd}\"\n MaxBkF = 1\n")
    def emit(k, line):
        name = f"{tag}__{k}"
        open(os.path.join(cfgdir, name + ".cfg"), "w").write(
            "SPECIFICATION Spec\nCHECK_DEADLOCK FALSE\n" + c + line + "\n")
        rows.append(name)
    emit("safety", "INVARIANT " + " ".join(INV))
    emit("outcome", "INVARIANT NoStaleStrip")
    if not wf:
        for p in PROP:
            if (p == "StripLands" and sm == "off") or (p == "SwitchLands" and wm == "off"):
                continue
            emit(p, f"PROPERTY {p}")
open(os.path.join(here, "strip-route-ack-cfgs.txt"), "w").write("\n".join(rows) + "\n")
print(len(rows))
