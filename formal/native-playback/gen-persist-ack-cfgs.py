#!/usr/bin/env python3
"""cfgs for spec/PersistAck.tla (PA_*) and spec/BlobDurable.tla (BD_*). Writes cfg/."""
import os, re
HERE = os.path.dirname(os.path.abspath(__file__))
CFG = os.path.join(HERE, "cfg")

def base_consts(name):
    txt = open(os.path.join(CFG, name + ".cfg")).read()
    return dict(re.findall(r"^\s+(\w+) = (\S+)$", txt, re.M))

def write(name, consts, invs=(), props=(), spec=False):
    lines = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in consts.items()]
    if spec:
        lines.append("SPECIFICATION SpecA")
    else:
        lines += ["INIT InitA", "NEXT NextA"]
    if invs:
        lines.append("INVARIANTS " + " ".join(invs))
    if props:
        lines.append("PROPERTIES " + " ".join(props))
    lines.append("CHECK_DEADLOCK FALSE")
    open(os.path.join(CFG, name + ".cfg"), "w").write("\n".join(lines) + "\n")
    return name

OFF = dict(ACK='"off"', COST='"resync"', CAT="1", T="1", LOAD="FALSE", MaxCrashA="0")
ROWS = [("admitted_lateack", "MB_C1"), ("big", "MB_C1"), ("admitted_native", "MB_C2"),
        ("big", "MB_C2"), ("unadmitted_skew", "MB_R22")]
names = []
# (a0) knob off: the HANDOFF-formal u1a/u2a/u3a rows, same constants, PersistAck module
for v in ("u1a", "u2a", "u3a"):
    for shape, inv in ROWS:
        c = base_consts(f"SHR_{v}_{shape}__{inv}")
        c.update(OFF)
        names.append(write(f"PA_off_{v}_{shape}__{inv}", c, ("TypeOK", "TypeOKA", inv)))

def on(v, ack, admitted=True, skew=False, load="TRUE", cost='"resync"', crash="1",
       land="2", div="1", nat="1", it="3", cat="1", t="1"):
    return dict(VARIANT=f'"{v}"', ADMITTED="TRUE" if admitted else "FALSE", MaxDiverge=div,
                MaxLand=land, MaxIter=it, MaxRetry="2", MaxNative=nat,
                SKEW="TRUE" if skew else "FALSE", ACK=f'"{ack}"', COST=cost, CAT=cat, T=t,
                LOAD=load, MaxCrashA=crash)

SAFE = ("TypeOKA", "NoIndetRetry", "MappingSound", "NoLostAck", "MemNotAhead")
for v in ("u2a", "u3a"):
    # (a1) prod ack under load + crash: safety + existing MB_*
    names.append(write(f"PA_prod_{v}_load__SAFE", on(v, "prod"), SAFE + ("MB_C1s", "MB_C2")))
    names.append(write(f"PA_prod_{v}_load_skew__MB_R22",
                       on(v, "prod", admitted=False, skew=True), SAFE + ("MB_R22",)))
    # MB_C1 as written, no crash: does an Indeterminate failure trip RetrySoundG?
    names.append(write(f"PA_prod_{v}_load_nocrash__MB_C1", on(v, "prod", crash="0"), ("MB_C1",)))
    for w in ("W_NoIndet", "W_LandedLate", "W_NeverLanded", "W_Reconciled"):
        names.append(write(f"PA_prod_{v}_load__{w}", on(v, "prod"), (w,)))
    # (a2) mutants
    names.append(write(f"PA_mretry_{v}_load__NoIndetRetry", on(v, "m_retry"), ("NoIndetRetry",)))
    names.append(write(f"PA_mearly_{v}_load__NoLostAck", on(v, "m_early"), ("NoLostAck",)))
    # (a3) øp 12/12: no other writer, no load, catalog cost; #1 fits, #2 does not
    rep = on(v, "prod", load="FALSE", crash="0", land="0", div="0", nat="0")
    names.append(write(f"PA_prod_{v}_repro__W_Repro12", rep, ("W_Repro12",)))
    names.append(write(f"PA_prod_{v}_repro__Repro12", rep, (), ("Repro12",), spec=True))
    names.append(write(f"PA_prod_{v}_repro__AllDone", rep, (), ("AllDone",), spec=True))
    fix = dict(rep, COST='"fix"')
    names.append(write(f"PA_fix_{v}_repro__AllDone", fix, (), ("AllDone",), spec=True))
    names.append(write(f"PA_fix_{v}_load__SAFE", dict(on(v, "prod"), COST='"fix"'),
                       SAFE + ("MB_C1s", "MB_C2")))

# (b) BlobDurable
def bd(mode, nb="3", nc="3", crash="1", fail="1", other="1"):
    return dict(MODE=f'"{mode}"', NB=nb, NC=nc, MaxCrash=crash, MaxFail=fail, MaxOther=other)

def bwrite(name, consts, invs):
    lines = ["CONSTANTS"] + [f"  {k} = {v}" for k, v in consts.items()]
    lines += ["INIT Init", "NEXT Next", "INVARIANTS " + " ".join(invs), "CHECK_DEADLOCK FALSE"]
    open(os.path.join(CFG, name + ".cfg"), "w").write("\n".join(lines) + "\n")
    names.append(name)

for m in ("resync", "safe"):
    bwrite(f"BD_{m}__SAFE", bd(m), ("TypeOK", "AckedDurable", "FlagSound" if m == "safe" else "TypeOK"))
    bwrite(f"BD_{m}__W_NoSkip", bd(m), ("W_NoSkip",))
    bwrite(f"BD_{m}__W_NoCrashAfterAck", bd(m), ("W_NoCrashAfterAck",))
bwrite("BD_safe_c2__SAFE", bd("safe", crash="2", fail="2", other="2"), ("TypeOK", "AckedDurable", "FlagSound"))
for m in ("m_early", "m_cache", "m_hash"):
    bwrite(f"BD_{m.replace('_', '')}__AckedDurable", bd(m), ("AckedDurable",))
    # each mutant needs its own trigger; show the others alone do not suffice
# m_hash: the unsynced earlier write is either another writer or this commit's own failed attempt
for m, off in (("m_early", dict(fail="0")), ("m_cache", dict(crash="0")),
               ("m_hash", dict(other="0", fail="0"))):
    bwrite(f"BD_{m.replace('_', '')}_notrigger__AckedDurable", bd(m, **off), ("AckedDurable",))

open(os.path.join(HERE, "persist-ack-cfgs.txt"), "w").write("\n".join(names) + "\n")
print(len(names), "cfgs")
