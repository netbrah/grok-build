---------------------------- MODULE CompactDiscovery ----------------------------
(* kp-bud item A (#49 @3366b6ce, RED 86979abb): a compaction that drops Discovery items
   while the native checkpoint source still holds their groups. The Selected plan's core is a
   pure per-request derivation from the checkpoint source + ledger
   (persistence.rs:590-634 -> prepare_native_history_core, native_search_history.rs:3296);
   prepare_rewrite (persistence.rs:1781-1926) rebases the ledger view links (a dropped item's
   link becomes SourceOnly) but leaves source.ordered_blocks, so the decision still Keeps the
   dropped groups and checked_native_messages refuses InvalidHistory (:4088/:4095-4096).
   FIX: "as_is"     decision = every source group (today)
        "keep"      compaction keeps every Discovery item the decision references
        "rederive"  decision = source groups whose view item survives (pure, per request)
        "late"      decision re-derived in a separate step after the rewrite commit
        "hybrid"    rederive, and compaction keeps pending (AwaitResults/ContinueOriginal) items *)
EXTENDS Naturals, FiniteSets
CONSTANTS FIX, N, DSIZE, W, MaxOther, MaxTurns, MaxCrash, PEND, GROW
Items == 1..N
MinOther == 1
VARIABLES view, src, pend, other, kd, stage, want, ih, bref, crashes, nsamp
vars == <<view, src, pend, other, kd, stage, want, ih, bref, crashes, nsamp>>

Size == other + DSIZE * Cardinality(view)
Decision == IF FIX \in {"as_is", "keep"} THEN src
            ELSE IF FIX = "late" THEN kd
            ELSE src \cap view
Droppable == IF FIX = "keep" THEN {}
             ELSE IF FIX = "hybrid" THEN view \ pend
             ELSE view

TypeOK == view \subseteq Items /\ src \subseteq Items /\ pend \subseteq src /\ view \subseteq src
          /\ other \in 1..(MaxOther + GROW) /\ kd \subseteq Items /\ stage \in {"idle", "compacted"}
          /\ want \in BOOLEAN /\ ih \in BOOLEAN /\ bref \in BOOLEAN

Init == view = {} /\ src = {} /\ pend = {} /\ other = 1 /\ kd = {} /\ stage = "idle"
        /\ want = FALSE /\ ih = FALSE /\ bref = FALSE /\ crashes = 0 /\ nsamp = 0

\* a user turn; g models the turn-start reconcile growing memory (D1) before the gate
Ask == ~want /\ nsamp < MaxTurns /\ want' = TRUE /\ bref' = FALSE
       /\ \E g \in 1..GROW : other' = (IF other + g > MaxOther THEN MaxOther ELSE other + g)
       /\ UNCHANGED <<view, src, pend, kd, stage, ih, crashes, nsamp>>

\* top-gate compaction: one atomic rewrite commit (compound or B_anchor); drops any droppable subset
Compact == want /\ stage = "idle" /\ Size > W
           /\ \E S \in SUBSET Droppable :
                /\ view' = view \ S /\ other' = MinOther
                /\ (S # {} \/ other # MinOther)  \* a compaction makes progress
                /\ stage' = (IF FIX = "late" THEN "compacted" ELSE "idle")
           /\ UNCHANGED <<src, pend, kd, want, ih, bref, crashes, nsamp>>

Rederive == stage = "compacted" /\ kd' = kd \cap view /\ stage' = "idle"
            /\ UNCHANGED <<view, src, pend, other, want, ih, bref, crashes, nsamp>>

\* nothing left to drop and still over: a visible budget refusal ends the turn
BudgetRefuse == want /\ stage = "idle" /\ Size > W /\ Droppable = {} /\ other = MinOther
                /\ want' = FALSE /\ bref' = TRUE
                /\ UNCHANGED <<view, src, pend, other, kd, stage, ih, crashes, nsamp>>

\* the Selected plan: kept members must equal the request's Discovery items
PlanRefuse == want /\ stage = "idle" /\ Size <= W /\ Decision # view /\ ~ih /\ ih' = TRUE
              /\ UNCHANGED <<view, src, pend, other, kd, stage, want, bref, crashes, nsamp>>

Sample == want /\ stage = "idle" /\ Size <= W /\ Decision = view
          /\ want' = FALSE /\ ih' = FALSE /\ nsamp' = nsamp + 1
          /\ \/ /\ UNCHANGED <<view, src, kd>> /\ pend' = {}
             \/ \E d \in Items \ src :
                  /\ src' = src \cup {d} /\ view' = view \cup {d} /\ kd' = kd \cup {d}
                  /\ pend' = (IF PEND THEN {d} ELSE {})
          /\ UNCHANGED <<other, stage, bref, crashes>>

\* a crash loses only the in-memory step between the rewrite commit and a late re-derive
Crash == crashes < MaxCrash /\ crashes' = crashes + 1 /\ stage' = "idle"
         /\ UNCHANGED <<view, src, pend, other, kd, want, ih, bref, nsamp>>

Next == Ask \/ Compact \/ Rederive \/ BudgetRefuse \/ PlanRefuse \/ Sample \/ Crash
Spec == Init /\ [][Next]_vars /\ WF_vars(Compact) /\ WF_vars(Rederive) /\ WF_vars(BudgetRefuse)
        /\ WF_vars(Sample) /\ WF_vars(PlanRefuse)

NoInvalidHistory == ~ih
PendingKept == pend \subseteq view
\* a budget refusal is needed only if even dropping every non-pending Discovery item cannot fit
NoNeedlessRefuse == bref => MinOther + DSIZE * Cardinality(pend) > W
\* every turn ends (no InvalidHistory refuse loop; Selected not lost)
TurnCompletes == [](want => <>~want)
\* every turn that can fit samples
TurnSamples == \A k \in 0..MaxTurns : [](want /\ nsamp = k => <>(nsamp > k \/ bref))
==============================================================================
