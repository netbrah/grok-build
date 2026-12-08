----------------------------- MODULE EstimateRaise -----------------------------
(* kp-bud item B (#49 9ee26a10): adopt_native_projection and the c32 re-derive swap memory and
   call raise_token_estimate_to_history (actor/mod.rs:1499-1512): the estimate
   total_tokens + estimated_tokens_since_model is raised to the new history's size, never
   lowered. A compaction installs through install_rewritten_conversation (mutations.rs:383-396):
   since := 0, total := reseed_total_tokens(base) = min(base * ratio, pre total_tokens)
   (mutations.rs:1660-1675; ratio = 1 here). A model response reseeds total from the provider.
   RAISE: "none" (before 9ee26a10) | "raise" (9ee26a10) | "exact" (estimate := history)
   CAP:   "total" (cap at pre total_tokens, today) | "full" (cap at total + since)
   D1:    the turn-start reconcile adopts before the top gate (else at the registration)
   COMPACT: the top gate may compact (else refuse-only) *)
EXTENDS Integers
CONSTANTS RAISE, CAP, D1, COMPACT, W, H0, MaxHist, SHRINK, COUT, MaxTurns
VARIABLES hist, total, since, pendd, phase, turns, over, needless
vars == <<hist, total, since, pendd, phase, turns, over, needless>>
Min(a, b) == IF a < b THEN a ELSE b
Max(a, b) == IF a > b THEN a ELSE b
Est == total + since
\* a landed projection grows memory; SHRINK adds after-images smaller than memory
DELTAS == IF SHRINK THEN {-2, -1, 1, 2, 3} ELSE {1, 2, 3}

TypeOK == hist \in 1..MaxHist /\ phase \in {"idle", "adopt0", "gate", "compact", "reg"}
          /\ over \in BOOLEAN /\ needless \in BOOLEAN

Init == hist = H0 /\ total = H0 /\ since = 0 /\ pendd = 0 /\ phase = "idle" /\ turns = 0
        /\ over = FALSE /\ needless = FALSE

\* adopt a landed projection (or a divergent re-derive) that moves memory by pendd
AdoptVals(h) == LET nh == Max(1, Min(MaxHist, h + pendd)) IN
  [h |-> nh,
   s |-> CASE RAISE = "none"  -> since
           [] RAISE = "raise" -> IF nh > Est THEN since + (nh - Est) ELSE since
           [] RAISE = "exact" -> nh - total]

\* a projection lands in the background between turns
Land == phase = "idle" /\ pendd = 0 /\ \E d \in DELTAS : pendd' = d
        /\ UNCHANGED <<hist, total, since, phase, turns, over, needless>>

Ask == phase = "idle" /\ turns < MaxTurns /\ hist < MaxHist
       /\ hist' = hist + 1 /\ since' = since + 1 /\ turns' = turns + 1
       /\ phase' = (IF D1 THEN "adopt0" ELSE "gate")
       /\ UNCHANGED <<total, pendd, over, needless>>

Adopt0 == phase = "adopt0" /\ LET v == AdoptVals(hist) IN hist' = v.h /\ since' = v.s
          /\ pendd' = 0 /\ phase' = "gate" /\ UNCHANGED <<total, turns, over, needless>>

Refuse == phase' = "idle" /\ needless' = (needless \/ hist <= W)
          /\ UNCHANGED <<hist, total, since, pendd, turns, over>>

Gate == phase = "gate" /\
        IF Est <= W THEN phase' = "reg" /\ UNCHANGED <<hist, total, since, pendd, turns, over, needless>>
        ELSE IF COMPACT THEN phase' = "compact" /\ UNCHANGED <<hist, total, since, pendd, turns, over, needless>>
        ELSE Refuse

\* compaction output c (may still be over the window when COUT > W), then the post-compaction check
Compact == phase = "compact" /\ \E c \in 1..Min(hist, COUT) :
             LET nt == IF CAP = "total" THEN Min(c, total) ELSE Min(c, Est) IN
             /\ hist' = c /\ total' = nt /\ since' = 0
             /\ (IF nt <= W THEN phase' = "reg" /\ needless' = needless
                 ELSE phase' = "idle" /\ needless' = (needless \/ c <= W))
             /\ UNCHANGED <<pendd, turns, over>>

\* registration: pre-D1 adopts here; then the refuse-only gate; then the sample (reseeds total)
Reg == phase = "reg" /\
       LET v == IF D1 THEN [h |-> hist, s |-> since] ELSE AdoptVals(hist) IN
       IF v.s + total > W
       THEN phase' = "idle" /\ hist' = v.h /\ since' = v.s /\ pendd' = (IF D1 THEN pendd ELSE 0)
            /\ needless' = (needless \/ v.h <= W) /\ UNCHANGED <<total, turns, over>>
       ELSE phase' = "idle" /\ over' = (over \/ v.h > W) /\ pendd' = (IF D1 THEN pendd ELSE 0)
            /\ hist' = Min(MaxHist, v.h + 1) /\ total' = Min(MaxHist, v.h + 1) /\ since' = 0
            /\ UNCHANGED <<turns, needless>>

Next == Land \/ Ask \/ Adopt0 \/ Gate \/ Compact \/ Reg
Spec == Init /\ [][Next]_vars

NoOverBudgetSample == ~over
NoRefuseWhileFits == ~needless
EstNotBelowHist == phase = "gate" => Est >= hist
==============================================================================
