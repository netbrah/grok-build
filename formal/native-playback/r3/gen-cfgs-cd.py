#!/usr/bin/env python3
# r3 C/D cfgs for ../spec/CipherSwitchR3.tla, built from the r2 QA cfgs (../cfg/FC_qa_*).
import os, re
SRC = "../cfg"
def base(name):
    t = open(f"{SRC}/{name}.cfg").read()
    return re.sub(r"INVARIANTS .*\n", "", t)
def emit(tag, src, invs, **kv):
    t = base(src)
    for k, v in kv.items():
        if re.search(rf"^  {k} = ", t, re.M): t = re.sub(rf"^  {k} = .*$", f"  {k} = {v}", t, flags=re.M)
        else: t = t.replace("  MaxItems", f"  {k} = {v}\n  MaxItems", 1)
    for inv in invs:
        open(f"cfg/R3_{tag}__{inv}.cfg", "w").write(t + f"INVARIANTS TypeOK {inv}\n")
os.makedirs("cfg", exist_ok=True)
W = '{"wf", "au"}'
new = dict(IMPL='"r2"', FAILMAX=1, FKINDS=W, COMPACT="FALSE", CFAIL="FALSE")
# C: gap-A variants on the h1 marker
CV = {"r2II":     dict(IMPL='"r2"', CLEARALL="FALSE"),
      "r2I":      dict(IMPL='"r2"', CLEARALL="TRUE"),
      "nmclr_b1": dict(IMPL='"nmclr"'),
      "retry_b1": dict(IMPL='"retry"'),
      "r2II_b1wf": dict(IMPL='"r2"', CLEARALL="FALSE", FKINDS='{"wf"}'),
      "nmclr_b1wf": dict(IMPL='"nmclr"', FKINDS='{"wf"}'),
      "retry_b1wf": dict(IMPL='"retry"', FKINDS='{"wf"}'),
      "nmclr_ubwf": dict(IMPL='"nmclr"', FAILMAX=4, FKINDS='{"wf"}'),
      "retry_ubwf": dict(IMPL='"retry"', FAILMAX=4, FKINDS='{"wf"}'),
      "retry_ubau": dict(IMPL='"retry"', FAILMAX=4, FKINDS='{"au"}'),
      "retry_ub":   dict(IMPL='"retry"', FAILMAX=4)}
CINV = ["No400", "Err1", "Err2", "Err3", "NoNonClaudeSig", "Drop1"]
for f3 in ["strict", "fam3"]:
    for shp in ["h1", "resume", "crash", "p5"]:
        for vn, kv in CV.items():
            if vn == "r2I" and shp != "h1": continue
            emit(f"C_{f3}_{vn}_{shp}", f"FC_qa_{f3}_implII_{shp}__Err1",
                 CINV + (["W_ForcedWrite"] if vn.startswith("retry") and shp == "h1" else []), **{**new, **kv})
# D: side window. r2 OPT row (btw only) vs compact success persisting the output; hook vs none
QINV = ["No400", "Err1", "Err2", "Err3", "NoNonClaudeSig", "NoClaudeCtOnResponses", "NoWipe", "NoDrop3", "Drop1",
        "P5_NoOrphanSig", "R13_OpenTurnClaudeKept"]
DV = {"hook_btw":     dict(SIDEHOOK="TRUE", COMPACT="FALSE"),
      "hook_compact": dict(SIDEHOOK="TRUE", COMPACT="TRUE", CFAIL="TRUE"),
      "nohook_compact": dict(SIDEHOOK="FALSE", COMPACT="TRUE", CFAIL="TRUE"),
      "hook_btw_retryub": dict(SIDEHOOK="TRUE", COMPACT="FALSE", PFAIL="TRUE", IMPL='"retry"', FAILMAX=4),
      "hook_compact_retryub": dict(SIDEHOOK="TRUE", COMPACT="TRUE", CFAIL="TRUE", PFAIL="TRUE", IMPL='"retry"', FAILMAX=4)}
for f3 in ["strict", "fam3"]:
    for vn, kv in DV.items():
        emit(f"D_{f3}_{vn}_side", f"FC_qa_{f3}_OPTsidehook_impl_side__Err1",
             QINV + (["W_Compact"] if "compact" in vn else []), **{**new, **kv})
print(len(os.listdir("cfg")))
