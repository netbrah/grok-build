#!/usr/bin/env python3
"""StripRoute cfgs: PLAIN x (SMODE, WMODE) x BOOTFAIL x STALE x UNANCH x RAW x WFAIL x MaxRO,
MaxCrash 1. Rows: safety (all), outcome (NoStaleStrip, all), liveness only with WFAIL = 0."""
import itertools, os
here = os.path.dirname(os.path.abspath(__file__))
cfgdir = os.path.join(here, "cfg"); os.makedirs(cfgdir, exist_ok=True)
INV = ["TypeOK", "NoNewWedge", "NoUnguardedUnderCompound", "NoLostUpdate", "MemChatAgree", "PinSound"]
PROP = ["RewriteLandsUnlessIndet", "StripLands", "SwitchLands"]
PLAINS = ["el", "stalehead", "el_tight_stale", "anyauth"]
MODES = ["bypass", "via_guard", "settle"]
PAIRS = [("off", "off")] + [(m, "off") for m in MODES] + [("off", m) for m in MODES] + [(m, m) for m in MODES]
rows = []
b = lambda x: str(bool(x)).upper()
for plain, (sm, wm), bf, st, ua, rw, wf, ro in itertools.product(
        PLAINS, PAIRS, [0, 1], [0, 1], [0, 1], [0, 1], [0, 1], [0, 1]):
    tag = f"SR_{plain}_s{sm}_w{wm}_bf{bf}_st{st}_ua{ua}_raw{rw}_wf{wf}_ro{ro}"
    c = (f"CONSTANTS\n PLAIN = \"{plain}\"\n SMODE = \"{sm}\"\n WMODE = \"{wm}\"\n BOOTFAIL = {b(bf)}\n"
         f" STALE = {b(st)}\n UNANCH = {b(ua)}\n RAW = {b(rw)}\n WFAIL = {b(wf)}\n MaxRO = {ro}\n"
         f" MaxCrash = 1\n MaxTry = 2\n MaxW = 2\n")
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
open(os.path.join(here, "strip-route-cfgs.txt"), "w").write("\n".join(rows) + "\n")
print(len(rows))
