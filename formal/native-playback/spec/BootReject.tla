----------------------------- MODULE BootReject -----------------------------
(* n17 orphan Pending primary + apex's bootstrap reject pass (HANDOFF-apex-n17-pending.md @e67175f).
   Focused companion to knowledge/formal/n17-leaserevoke LeaseRevoke.tla (same Crash shape:
   restart = NativeActorState::default, leases empty). Code map @0cca5a27c (= f6ee05987 for
   chat-state persistence.rs and actor/mutations.rs):
   - capture writes record Pending + group LivePending (tool_use stop)  persistence.rs:3644, :4841-4852
   - live resolve needs the in-memory primary_pending                  mutations.rs:1182-1185
   - Rejected arm: abandon_response_effects (LivePending->AbandonedPending, terminal)
                                                                      persistence.rs:3445-3485
   - load cancel touches Committed only                               persistence.rs:3529-3542
   - every checkpoint write is a generation CAS                       (apex cite jsonl/mod.rs:2968-2970)
   - bootstrap: read, matches_history -> unavailable, load cancels    mutations.rs:718-761
   Process P1 is the live actor; BootReject runs in a fresh actor (restart, or a SECOND
   process on the same session dir when TWO = TRUE).
   MUT: "none" | "rescan" | "toCommitted" | "noCAS" | "stickyOnFail" | "noAbandon"
        | "notIdempotent" | "staleBoot" | "noPass" (EL M1: pass disabled) | "abandonAny" (the reject
        abandons a Completed group too)
   grok-build formal/ port @5c15c6b1 (n17 ii re-pin): capture leaves g LivePending ("Live", tool_use
   stop) or Completed ("Done", stu+result, the kpih fixture); the Rejected arm abandons only a
   LivePending group (abandon_response_effects persistence.rs:3461-3466@5c15c6b1). *)
EXTENDS Naturals, FiniteSets
CONSTANTS K, MUT, TWO, SWITCH, MaxGen

VARIABLES prim, grp, gen, own, aGen, aSticky, alive, snap, bGen, bUn, bootDone, stale,
          rlog, clog, refusedB, boots
vars == <<prim, grp, gen, own, aGen, aSticky, alive, snap, bGen, bUn, bootDone, stale,
          rlog, clog, refusedB, boots>>

Init == /\ prim = [k \in K |-> "none"] /\ grp = [k \in K |-> "none"] /\ gen = 0
        /\ own = {} /\ aGen = 0 /\ aSticky = FALSE /\ alive = TRUE
        /\ snap = {} /\ bGen = 0 /\ bUn = FALSE /\ bootDone = FALSE /\ stale = FALSE
        /\ rlog = {} /\ clog = {} /\ refusedB = FALSE /\ boots = 0

CASok(view) == MUT = "noCAS" \/ view = gen

\* live actor P1: capture (Pending, group LivePending), then either resolve or a shell timeout
Capture(k) == /\ alive /\ ~aSticky /\ prim[k] = "none" /\ gen < MaxGen /\ CASok(aGen)
              /\ prim' = [prim EXCEPT ![k] = "Pending"] /\ grp' \in {[grp EXCEPT ![k] = "Live"], [grp EXCEPT ![k] = "Done"]}
              /\ gen' = gen + 1 /\ aGen' = gen + 1 /\ own' = own \cup {k}
              /\ UNCHANGED <<aSticky, alive, snap, bGen, bUn, bootDone, stale, rlog, clog, refusedB, boots>>
\* live resolve Committed; a CAS miss or a non-Pending record fails closed (sticky)
Resolve(k) == /\ alive /\ ~aSticky /\ k \in own /\ gen < MaxGen
              /\ IF CASok(aGen) /\ prim[k] = "Pending"
                   THEN /\ prim' = [prim EXCEPT ![k] = "Committed"] /\ gen' = gen + 1 /\ aGen' = gen + 1
                        /\ clog' = clog \cup {[k |-> k, over |-> prim[k]]}
                        /\ UNCHANGED aSticky
                   ELSE /\ aSticky' = TRUE /\ UNCHANGED <<prim, gen, aGen, clog>>
              /\ own' = own \ {k}
              /\ UNCHANGED <<grp, alive, snap, bGen, bUn, bootDone, stale, rlog, refusedB, boots>>
\* restart: P1 dies (TWO = FALSE) or a second process boots beside it (TWO = TRUE)
Boot == /\ boots < 2 /\ ~(bootDone = FALSE /\ boots > 0)
        /\ boots' = boots + 1
        /\ alive' = IF TWO THEN alive ELSE FALSE
        /\ own' = IF TWO THEN own ELSE {}
        /\ stale' \in BOOLEAN                         \* checkpoint failed matches_history
        /\ bUn' = stale'
        /\ bGen' = gen
        /\ snap' = IF SWITCH /\ MUT # "noPass" /\ (~stale' \/ MUT = "staleBoot")
                     THEN {k \in K : prim[k] = "Pending" /\ (MUT = "notIdempotent" => TRUE)}
                          \cup (IF MUT = "notIdempotent" THEN {k \in K : prim[k] = "Rejected"} ELSE {})
                     ELSE {}
        /\ bootDone' = FALSE
        \* existing load cancel (status quo, not under test; its own CAS write is not modelled):
        \* a Committed primary's LivePending group is abandoned (mutations.rs:1420-1457, :761)
        /\ grp' = [k \in K |-> IF ~stale' /\ prim[k] = "Committed" /\ grp[k] = "Live" THEN "Abandoned" ELSE grp[k]]
        /\ UNCHANGED <<prim, gen, aGen, aSticky, rlog, clog, refusedB>>
\* "rescan" mutant: a later registration in the SAME live process re-scans the disk
Rescan == /\ MUT = "rescan" /\ alive /\ boots = 0
          /\ snap' = {k \in K : prim[k] = "Pending"} /\ bGen' = aGen /\ bootDone' = FALSE /\ boots' = 1
          /\ UNCHANGED <<prim, grp, gen, own, aGen, aSticky, alive, bUn, stale, rlog, clog, refusedB>>
BootReject(k) == /\ boots > 0 /\ ~bootDone /\ k \in snap /\ gen < MaxGen
                 /\ IF CASok(bGen) /\ (prim[k] = "Pending" \/ MUT = "notIdempotent")
                      THEN /\ prim' = [prim EXCEPT ![k] = IF MUT = "toCommitted" THEN "Committed" ELSE "Rejected"]
                           /\ grp' = [grp EXCEPT ![k] = IF MUT = "noAbandon" THEN grp[k]
                                                        ELSE IF grp[k] = "Live" \/ MUT = "abandonAny" THEN "Abandoned" ELSE grp[k]]
                           /\ gen' = gen + 1 /\ bGen' = gen + 1
                           /\ rlog' = rlog \cup {[k |-> k, over |-> prim[k], ownedLive |-> (k \in own /\ ~TWO), stale |-> stale]}
                           /\ UNCHANGED <<bUn, refusedB>>
                      ELSE /\ refusedB' = TRUE
                           /\ bUn' = (bUn \/ MUT = "stickyOnFail")
                           /\ UNCHANGED <<prim, grp, gen, bGen, rlog>>
                 /\ snap' = snap \ {k}
                 /\ UNCHANGED <<own, aGen, aSticky, alive, bootDone, stale, clog, boots>>
BootEnd == /\ boots > 0 /\ ~bootDone /\ snap = {} /\ bootDone' = TRUE
           /\ UNCHANGED <<prim, grp, gen, own, aGen, aSticky, alive, snap, bGen, bUn, stale, rlog, clog, refusedB, boots>>

Next == \/ \E k \in K : Capture(k) \/ Resolve(k) \/ BootReject(k)
        \/ Boot \/ Rescan \/ BootEnd
Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ \A k \in K : WF_vars(BootReject(k)) /\ WF_vars(BootEnd)

Orphans == {k \in K : prim[k] = "Pending" /\ k \notin own}
\* I1 NoOrphanAfterBoot: a clean, unrefused boot leaves no ownerless Pending from its snapshot
I1 == (bootDone /\ SWITCH /\ ~stale /\ ~refusedB /\ ~TWO) => Orphans = {}
\* I2 OnlyPendingToRejected (+ never a live same-process lease)
I2 == \A r \in rlog : r.over = "Pending" /\ ~r.ownedLive
I2b == \A k \in K : prim[k] = "Rejected" => grp[k] \in {"Abandoned", "Done"}   \* never LivePending
\* q1 oracle per shape: the reject turns LivePending into AbandonedPending and leaves Completed alone
CompletedKept == [][\A k \in K : grp[k] = "Done" => grp'[k] = "Done"]_vars
W_RejectedCompleted == \A k \in K : ~(prim[k] = "Rejected" /\ grp[k] = "Done")
W_RejectedAbandoned == \A k \in K : ~(prim[k] = "Rejected" /\ grp[k] = "Abandoned")
\* I4 CAS fence: no commit lands over a non-Pending record
I4 == \A c \in clog : c.over = "Pending"
\* I6 a refused / failed orphan write never makes the booting actor unavailable
I6 == bUn => stale
\* M7 guard: no orphan write from a boot whose checkpoint failed matches_history
NoStaleWrite == \A r \in rlog : ~r.stale
\* existing SafeRefuse analogue: a sticky live actor never commits again (enforced by guard) and
\* never leaves a Committed over a Rejected
SafeRefuse == \A k \in K : prim[k] = "Committed" => \A r \in rlog : r.k # k \/ r.over = "Committed"
\* planner edge (native_search_history.rs:928-953): an ownerless LivePending group refuses a Fresh send
NoOrphanRefusal == (bootDone /\ ~stale /\ ~refusedB /\ ~TWO /\ SWITCH) => \A k \in K : ~(grp[k] = "Live" /\ k \notin own)
\* I5 reserve monotone: the pass only lowers |Pending| (checked as an action property)
I5 == [][(snap' # snap) => Cardinality({k \in K : prim'[k] = "Pending"}) <= Cardinality({k \in K : prim[k] = "Pending"})]_vars
StatusQuoWedge == (bootDone /\ ~stale /\ ~TWO) => \A k \in K : ~(grp[k] = "Live" /\ k \notin own)
Live == (SWITCH /\ boots > 0) ~> bootDone
W_OrphanRejected == rlog = {}
W_LiveResolveRefused == ~(aSticky /\ rlog # {})
=============================================================================
