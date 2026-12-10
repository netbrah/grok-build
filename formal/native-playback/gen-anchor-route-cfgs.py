#!/usr/bin/env python3
"""AnchorRoute cfgs: ROUTE x PLAIN x BOOTFAIL x STALE x NEWER x UNANCH x MaxRO x MaxCrash,
one row per property set (safety, outcome, RewriteLands, RewriteLandsUnlessIndet), plus
witness rows. Rows with _ua0 are the 494289bf pass's rows under their old names minus _ua0."""
import itertools, os
here = os.path.dirname(os.path.abspath(__file__))
cfgdir = os.path.join(here, "cfg"); os.makedirs(cfgdir, exist_ok=True)
INV = ["TypeOK", "NoNewWedge", "NoUnguardedUnderCompound", "NoLostUpdate", "MemChatAgree"]
OUTCOME = ["FreshLandsCompound", "StaleLandsPlain"]
PROP = ["RewriteLands", "RewriteLandsUnlessIndet"]
ROUTES = ["base", "cc", "el"]
PLAINS = ["af", "any", "el", "el_stale", "stalehead", "el_tight", "el_tight_stale"]
rows = []
def consts(route, plain, bf, st, nw, ua, ro, cr):
    b = lambda x: str(bool(x)).upper()
    return (f"CONSTANTS\n ROUTE = \"{route}\"\n PLAIN = \"{plain}\"\n BOOTFAIL = {b(bf)}\n"
            f" STALE = {b(st)}\n NEWER = {b(nw)}\n UNANCH = {b(ua)}\n MaxRO = {ro}\n MaxCrash = {cr}\n MaxTry = 2\n")
def emit(name, c, inv=None, prop=None):
    body = "SPECIFICATION Spec\nCHECK_DEADLOCK FALSE\n" + c
    body += ("INVARIANT " + " ".join(inv) + "\n") if inv else f"PROPERTY {prop}\n"
    open(os.path.join(cfgdir, name + ".cfg"), "w").write(body)
    rows.append(name)
for route, plain, bf, st, nw, ua, ro, cr in itertools.product(
        ROUTES, PLAINS, [0, 1], [0, 1], [0, 1], [0, 1], [0, 1], [0, 1]):
    tag = f"AR_{route}_{plain}_bf{bf}_st{st}_nw{nw}_ua{ua}_ro{ro}_cr{cr}"
    c = consts(route, plain, bf, st, nw, ua, ro, cr)
    emit(f"{tag}__safety", c, inv=INV)
    emit(f"{tag}__outcome", c, inv=OUTCOME)
    for p in PROP:
        emit(f"{tag}__{p}", c, prop=p)
for route in ROUTES:
    c = consts(route, "af", 0, 0, 0, 0, 0, 0)
    tag = f"ARW_{route}_af_bf0_st0_nw0_ua0_ro0_cr0"
    emit(f"{tag}__W_FreshStale", c, inv=["W_FreshStale"])
    emit(f"{tag}__W_Lands", c, inv=["W_Lands"])
open(os.path.join(here, "anchor-route-cfgs.txt"), "w").write("\n".join(rows) + "\n")
print(len(rows))
