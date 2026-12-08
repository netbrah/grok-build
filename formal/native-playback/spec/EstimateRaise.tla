----------------------------- MODULE EstimateRaise -----------------------------
(* kp-bud item B (#49 9ee26a10): adopt_native_projection and the c32 re-derive swap memory and
   call raise_token_estimate_to_history (actor/mod.rs:1499-1512): the estimate
   total_tokens + estimated_tokens_since_model is raised to the new history's size, never
   lowered. A compaction installs through install_rewritten_conversation (mutations.rs:383-396):
   since := 0, total := reseed_total_tokens(base) = min(base * ratio, pre total_tokens)
   (mutations.rs:1660-1675; ratio = 1 here). A model response reseeds total from the provider.
   RAISE: "none" (before 9ee26a10) | "raise" (9ee26a10: floor the estimate to the history, never
          lowers) | "delta" (#49 d54a7419 swap_native_conversation, actor/mod.rs:1498-1514: add
          max(0, est(after) - est(before)) to estimated_tokens_since_model) | "both" (N-me2: raise by
          max(delta, floor-to-history)) | "exact" (estimate := history)
   CAP:   "total" (cap at pre total_tokens, today) | "full" (cap at total + since)
   D1:    the turn-start reconcile adopts before the top gate (else at the registration)
   COMPACT: the top gate may compact (else refuse-only)
   OV:    provider overhead already in total_tokens (a model-reported total is hist + OV); the
          true size of a history h is h + OV, and the window is checked against the true size
   LOW:   stale-low base: the initial total_tokens is LOW under the history's true size (a resumed
          session whose persisted provider total predates the items appended after that response)
   MaxBump: unreconciled growth: memory's history grows with no estimate change (an estimate that
          lags the history), at most this many times *)
EXTENDS Integers
CONSTANTS RAISE, CAP, D1, COMPACT, W, H0, MaxHist, SHRINK, COUT, MaxTurns, OV, MaxBump, LOW
VARIABLES hist, total, since, pendd, phase, turns, over, needless, bumps
vars == <<hist, total, since, pendd, phase, turns, over, needless, bumps>>
Min(a, b) == IF a < b THEN a ELSE b
Max(a, b) == IF a > b THEN a ELSE b
Est == total + since
\* a landed projection grows memory; SHRINK adds after-images smaller than memory
DELTAS == IF SHRINK THEN {-2, -1, 1, 2, 3} ELSE {1, 2, 3}

TypeOK == hist \in 1..MaxHist /\ phase \in {"idle", "adopt0", "gate", "compact", "reg"}
          /\ over \in BOOLEAN /\ needless \in BOOLEAN

Init == hist = H0 /\ total = Max(0, H0 + OV - LOW) /\ bumps = 0 /\ since = 0 /\ pendd = 0 /\ phase = "idle" /\ turns = 0
        /\ over = FALSE /\ needless = FALSE

\* adopt a landed projection (or a divergent re-derive) that moves memory by pendd
AdoptVals(h) == LET nh == Max(1, Min(MaxHist, h + pendd)) IN
  [h |-> nh,
   s |-> CASE RAISE = "none"  -> since
           [] RAISE = "raise" -> IF nh > Est THEN since + (nh - Est) ELSE since
           [] RAISE = "both"  -> since + Max(IF nh > h THEN nh - h ELSE 0, IF nh > Est THEN nh - Est ELSE 0)
           [] RAISE = "delta" -> since + (IF nh > h THEN nh - h ELSE 0)
           [] RAISE = "exact" -> nh - total]

\* a projection lands in the background between turns
Land == phase = "idle" /\ pendd = 0 /\ \E d \in DELTAS : pendd' = d
        /\ UNCHANGED <<hist, total, since, phase, turns, over, needless, bumps>>

Ask == phase = "idle" /\ turns < MaxTurns /\ hist < MaxHist
       /\ hist' = hist + 1 /\ since' = since + 1 /\ turns' = turns + 1
       /\ phase' = (IF D1 THEN "adopt0" ELSE "gate")
       /\ UNCHANGED <<total, pendd, over, needless, bumps>>

Adopt0 == phase = "adopt0" /\ LET v == AdoptVals(hist) IN hist' = v.h /\ since' = v.s
          /\ pendd' = 0 /\ phase' = "gate" /\ UNCHANGED <<total, turns, over, needless, bumps>>

Refuse == phase' = "idle" /\ needless' = (needless \/ hist + OV <= W)
          /\ UNCHANGED <<hist, total, since, pendd, turns, over, bumps>>

Gate == phase = "gate" /\
        IF Est <= W THEN phase' = "reg" /\ UNCHANGED <<hist, total, since, pendd, turns, over, needless, bumps>>
        ELSE IF COMPACT THEN phase' = "compact" /\ UNCHANGED <<hist, total, since, pendd, turns, over, needless, bumps>>
        ELSE Refuse

\* compaction output c (may still be over the window when COUT > W), then the post-compaction check
Compact == phase = "compact" /\ \E c \in 1..Min(hist, COUT) :
             LET nt == IF CAP = "total" THEN Min(c + OV, total) ELSE Min(c + OV, Est) IN
             /\ hist' = c /\ total' = nt /\ since' = 0
             /\ (IF nt <= W THEN phase' = "reg" /\ needless' = needless
                 ELSE phase' = "idle" /\ needless' = (needless \/ c + OV <= W))
             /\ UNCHANGED <<pendd, turns, over, bumps>>

\* registration: pre-D1 adopts here; then the refuse-only gate; then the sample (reseeds total)
Reg == phase = "reg" /\
       LET v == IF D1 THEN [h |-> hist, s |-> since] ELSE AdoptVals(hist) IN
       IF v.s + total > W
       THEN phase' = "idle" /\ hist' = v.h /\ since' = v.s /\ pendd' = (IF D1 THEN pendd ELSE 0)
            /\ needless' = (needless \/ v.h + OV <= W) /\ UNCHANGED <<total, turns, over, bumps>>
       ELSE phase' = "idle" /\ over' = (over \/ v.h + OV > W) /\ pendd' = (IF D1 THEN pendd ELSE 0)
            /\ hist' = Min(MaxHist, v.h + 1) /\ total' = Min(MaxHist, v.h + 1) + OV /\ since' = 0
            /\ UNCHANGED <<turns, needless, bumps>>

\* unreconciled growth: the history grows, the estimate does not follow
Bump == phase = "idle" /\ bumps < MaxBump /\ hist < MaxHist /\ hist' = hist + 1 /\ bumps' = bumps + 1
        /\ UNCHANGED <<total, since, pendd, phase, turns, over, needless>>

Next == Land \/ Ask \/ Adopt0 \/ Gate \/ Compact \/ Reg \/ Bump
Spec == Init /\ [][Next]_vars

NoOverBudgetSample == ~over
NoRefuseWhileFits == ~needless
EstNotBelowHist == phase = "gate" => Est >= hist
\* the estimate covers the history's true size (its own estimate plus the provider overhead)
EstCoversTrue == phase = "gate" => Est >= hist + OV
==============================================================================
