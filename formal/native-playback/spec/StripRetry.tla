------------------------------ MODULE StripRetry ------------------------------
(* F1: model-bound strip-retry on grok-build feat/catalogue-flip@e5a5ce0f.   *)
(* One Messages-wire turn. Facts (apex owes the refs.lock pin for this sha):*)
(*   strip + invalidate_encoded:                                            *)
(*     request_task.rs:739-760@e5a5ce0f                                     *)
(*     conversation.rs:1302-1308,1522-1570@e5a5ce0f                         *)
(*   persist on Completed or Failed:                                        *)
(*     model_bound_strip.rs:117-133@e5a5ce0f                                *)
(*     mutations.rs:126-132,734-748@e5a5ce0f                                *)
(*   Selected + no plan is MissingPlan; retry re-encodes, does not rebind:  *)
(*     request_validation.rs:238-272,342-351@e5a5ce0f (encode in            *)
(*     request_task.rs:335-351@e5a5ce0f); MissingPlan is not retryable      *)
(*     (request_validation.rs:636-639@e5a5ce0f).                            *)
(*   Discovery is kept; Reasoning and BackendToolCall are dropped:          *)
(*     conversation.rs:1550-1565@e5a5ce0f (JUDGE ruling 1, 4 @d7222b7a,     *)
(*     pin owed).                                                           *)
(* The production mode is Inactive (switch_projection.rs:152-153@e5a5ce0f). *)
(* MODE is a constant so the Selected path can be checked as the future     *)
(* native request the seeds name.                                           *)
EXTENDS Naturals

CONSTANTS
  MODE,          \* "Inactive" | "Selected"
  InitReason,    \* durable+request history starts with Reasoning
  InitDisc,      \* Discovery present (must survive the strip)
  InitBackend    \* BackendToolCall present

ASSUME MODE \in {"Inactive", "Selected"}
ASSUME InitReason \in BOOLEAN
ASSUME InitDisc \in BOOLEAN
ASSUME InitBackend \in BOOLEAN

VARIABLES
  pc,            \* "send" | "retrying" | "failed" | "done"
  reason,        \* durable history still has Reasoning
  disc,          \* durable history still has Discovery
  backend,       \* durable history still has BackendToolCall
  reqReason,     \* in-flight request still has Reasoning
  reqBackend,    \* in-flight request still has BackendToolCall
  plan,          \* NativeHistoryPlan is Some
  pendingStrip,  \* ModelBoundStateStripped emitted; persist waits for terminal
  last,          \* "none" | "ok" | "model_bound" | "MissingPlan" | "other"
  retries        \* model-bound strip retries used (at most one)

vars == <<pc, reason, disc, backend, reqReason, reqBackend, plan,
          pendingStrip, last, retries>>

TypeOK ==
  /\ pc \in {"send", "retrying", "failed", "done"}
  /\ reason \in BOOLEAN /\ disc \in BOOLEAN /\ backend \in BOOLEAN
  /\ reqReason \in BOOLEAN /\ reqBackend \in BOOLEAN
  /\ plan \in BOOLEAN /\ pendingStrip \in BOOLEAN
  /\ last \in {"none", "ok", "model_bound", "MissingPlan", "other"}
  /\ retries \in 0..1

Init ==
  /\ pc = "send"
  /\ reason = InitReason /\ disc = InitDisc /\ backend = InitBackend
  /\ reqReason = InitReason /\ reqBackend = InitBackend
  /\ plan = (MODE = "Selected")   \* Inactive keeps preparation/plan None
  /\ pendingStrip = FALSE
  /\ last = "none"
  /\ retries = 0

\* Pre-HTTP check, request_validation.rs:267-272@e5a5ce0f.
MissingPlanNow == MODE = "Selected" /\ ~plan
InactivePlanNow == MODE = "Inactive" /\ plan

CanStrip == reqReason \/ reqBackend

\* First (or retry) encode + send. A Selected request with no plan never
\* reaches the provider; MissingPlan is terminal.
Attempt ==
  /\ pc \in {"send", "retrying"}
  /\ (last # "model_bound" \/ retries = 1)  \* Strip owns the first model_bound step
  /\ \/ /\ MissingPlanNow
        /\ pc' = "failed"
        /\ last' = "MissingPlan"
        /\ UNCHANGED <<reason, disc, backend, reqReason, reqBackend,
                       plan, pendingStrip, retries>>
     \/ /\ InactivePlanNow
        /\ pc' = "failed"
        /\ last' = "other"
        /\ UNCHANGED <<reason, disc, backend, reqReason, reqBackend,
                       plan, pendingStrip, retries>>
     \/ /\ ~MissingPlanNow /\ ~InactivePlanNow
        /\ \/ /\ pc' = "done"          \* provider 200
              /\ last' = "ok"
              /\ UNCHANGED <<reason, disc, backend, reqReason, reqBackend,
                             plan, pendingStrip, retries>>
           \/ /\ CanStrip              \* provider model-bound history error
              /\ pc' = "retrying"      \* decision pending: Strip or fail-closed
              /\ last' = "model_bound"
              /\ UNCHANGED <<reason, disc, backend, reqReason, reqBackend,
                             plan, pendingStrip, retries>>
           \/ /\ last' = "other"       \* any other terminal provider failure
              /\ pc' = "failed"
              /\ UNCHANGED <<reason, disc, backend, reqReason, reqBackend,
                             plan, pendingStrip, retries>>

\* RetryWithModelBoundStateStrip: drop request items, clear plan, emit
\* persistable event, one retry. 0 items => fail closed, no event.
Strip ==
  /\ pc = "retrying"
  /\ last = "model_bound"
  /\ retries = 0
  /\ IF CanStrip
     THEN /\ reqReason' = FALSE
          /\ reqBackend' = FALSE
          /\ plan' = FALSE            \* invalidate_encoded -> invalidate_plan
          /\ pendingStrip' = TRUE
          /\ retries' = 1
          /\ pc' = "retrying"         \* next Attempt is the retry
          /\ last' = "model_bound"
          /\ UNCHANGED <<reason, disc, backend>>
     ELSE /\ pc' = "failed"           \* fail closed, no persistable event
          /\ UNCHANGED <<reason, disc, backend, reqReason, reqBackend,
                         plan, pendingStrip, last, retries>>

\* Terminal persist: Completed or Failed, model_bound_strip.rs:117-133.
Persist ==
  /\ pc \in {"failed", "done"}
  /\ pendingStrip
  /\ reason' = FALSE
  /\ backend' = FALSE
  /\ pendingStrip' = FALSE
  /\ UNCHANGED <<pc, disc, reqReason, reqBackend, plan, last, retries>>

Term ==
  /\ pc \in {"failed", "done"}
  /\ ~pendingStrip
  /\ UNCHANGED vars

Next == Attempt \/ Strip \/ Persist \/ Term
Spec == Init /\ [][Next]_vars

\* ---- invariants ----------------------------------------------------------

\* Discovery is not model-bound and must survive the strip.
DiscoveryKept == disc = InitDisc

\* MissingPlan is a Selected-only refusal.
MissingPlanOnlySelected == last = "MissingPlan" => MODE = "Selected"

\* After a Selected strip, the retry cannot rebind a plan, so the turn
\* ends in MissingPlan (the suspected hole).
SelectedStripEndsMissingPlan ==
  (MODE = "Selected" /\ retries = 1 /\ pc \in {"failed", "done"}
    /\ ~pendingStrip) => (pc = "failed" /\ last = "MissingPlan")

\* Persist is not success-gated: a Failed turn with a pending strip has
\* either not yet taken Persist, or has already dropped durable reasoning.
PersistOnFailedEnabled ==
  (pc = "failed" /\ pendingStrip) => (InitReason \/ InitBackend)

\* Inv2 (the question): no reachable sequence loses reasoning continuity
\* without recovering the turn. Expected VIOLATED when InitReason and
\* a strip is persisted on a failed retry (Selected => MissingPlan).
ContinuityOrRecovered ==
  ~(/\ InitReason
    /\ ~reason                 \* durable reasoning gone
    /\ pc = "failed")          \* turn not recovered

\* ---- non-vacuity witnesses (each expected VIOLATED on a suitable Init) --

W_NoSelectedMissingPlan == ~(MODE = "Selected" /\ pc = "failed"
                             /\ last = "MissingPlan" /\ ~reason)
W_NoPersistOnFail       == ~(pc = "failed" /\ ~pendingStrip /\ retries = 1
                             /\ ~reason /\ InitReason)
W_NoInactiveSuccess     == ~(MODE = "Inactive" /\ pc = "done" /\ last = "ok")
W_NoSelectedFirstOK     == ~(MODE = "Selected" /\ pc = "done" /\ last = "ok"
                             /\ retries = 0)
W_NoDiscoverySurvive    == ~(InitDisc /\ disc /\ retries = 1 /\ ~reason)
=============================================================================
