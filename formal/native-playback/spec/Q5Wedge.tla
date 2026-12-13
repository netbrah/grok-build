------------------------------ MODULE Q5Wedge ------------------------------
(* kp-int-hosted q5 + n17 boot: one Messages server Discovery group g on a Selected session.
   Code map @0cca5a27c (planner, store) and @1ab307a40 (F3 encoder drop):
   - group state at capture: Completed iff stu+result, else LivePending iff Accepted+tool_use,
     else AbandonedPending + terminal marker            chat-state persistence.rs:4841-4900
   - planner, pending group: abandoned|terminal -> OmitSendOnly iff terminal and
     (Fresh or cancelled-results tail), else Incomplete; Fresh -> Incomplete;
     live_binding must be g's origin (Results tail + LiveBound)  native_search_history.rs:928-1003
   - every ledger group is planned every turn (no view filter)  projection.rs:1701,1824
   - planner Err -> native_history_compound_refused; checked_bound Err -> native_history_plan_refused;
     neither retried nor demoted                         turn.rs:3557-3583,5577-5591,5615-5635
   - cancel transition (next prompt, Committed primary only): LivePending -> AbandonedPending
     + Cancelled terminal                                persistence.rs:3445-3485,3529-3542
   - Selected mode demote only for client-kind / non-round-tripping / unpaired-result Discovery
                                                         switch_projection.rs:548-560, messages.rs:1049-1086
   - form latch: set only by an Inactive send with Discovery; cleared by compaction iff no
     Discovery survives                                  turn.rs:3671-3686, compaction.rs:3456-3477
   - F3: encoder drops unanswered stu whose following user run has text or is empty
                                                         conversation.rs:3441-3517, messages.rs:904-915 @1ab307a40
   Flags: OMIT  = planner omits an abandoned+terminal group for every tail (fix A)
          BOOT  = bootstrap reject pass on restart: ownerless Pending primary -> Rejected
                  (apex n17 proposal; LivePending -> AbandonedPending + terminal)
          FALLBACK = a refused Selected turn falls back to an Inactive send (fix B)
          STRIPLIVE = planner omits an ownerless LivePending group (fix C) *)
EXTENDS Naturals
CONSTANTS OMIT, BOOT, FALLBACK, STRIPLIVE, JOIN, NARROW, UNCAP, WIDE, OWNNOENTRY, MIXED, MaxCrash, MaxCompact
\* MIXED = TRUE (n17 ii q3, PR #79 ea7de936): the environment may deliver "MixedOwnNewer" = one results tail holding g's
\*   OWN cancelled id (Unavailable, g's response) plus a result of a newer response. Neither tail arm admits it
\*   (native_cancelled_results_tail needs every id Unavailable for g's response; native_later_results_tail refuses any
\*   id with an entry from g's response or older), so the planner refuses it. Whether code can produce it: handoff q3.
\* NARROW = TRUE: OMIT only for a results tail of a NEWER captured response (apex amended A, HANDOFF-apex-n17-pending.md@1d820d5);
\*   Fresh and the same-response cancelled tail (CancelMixed) are admitted by the existing arm either way.
\* WIDE   = TRUE (with OMIT): apex option (ii): admit a terminal results tail when NO result id has a waiting
\*   entry from g's response or an older one (= OtherResults, UncapResults, and OwnNoEntry); refuses nothing else.
\* OWNNOENTRY = TRUE: the environment may deliver "OwnNoEntry" = a tail answering g's OWN response whose id has
\*   no waiting entry (breaks apex premise 2: only an empty-id tool_use or an uncaptured g response could do it).
\* UNCAP  = TRUE: the environment may also deliver a results tail whose response has no waiting_clients entry
\* JOIN = TRUE: after a ContinueOriginal send the provider always answers g (a later lone result joins g -> Completed)

States == {"Completed", "Live", "Abandoned"}
Inputs == {"none", "Fresh", "OwnResults", "OtherResults", "UncapResults", "OwnNoEntry", "CancelMixed", "MixedOwnNewer"}
VARIABLES g, term, owner, prim, input, latch, inView, out, lastAct, crashes, compacts, responded, omitted
vars == <<g, term, owner, prim, input, latch, inView, out, lastAct, crashes, compacts, responded, omitted>>

\* initial capture: the response that left g
Init == /\ \E s \in States :
             /\ g = s
             /\ term = (s = "Abandoned")
        /\ owner = (g = "Live")          \* a live lease holds primary_pending for a tool_use stop
        /\ prim \in IF g = "Live" THEN {"Pending", "Committed"} ELSE {"Committed"}
        /\ input = "none" /\ latch = FALSE /\ inView = TRUE
        /\ out = "none" /\ lastAct = "none" /\ crashes = 0 /\ compacts = 0
        /\ responded = FALSE /\ omitted = FALSE

\* native_pending_action + completed arm, as a pure function.
\* (v2 fix: once g is abandoned+terminal its response's clients are Unavailable, so a pending
\*  "OwnResults" tail is the cancelled same-response tail = native_cancelled_results_tail, admitted today.)
Planner(gs, t, inp, own) ==
  IF gs = "Completed" THEN "keep"
  ELSE IF gs = "Abandoned" \/ t THEN
     IF (t /\ inp \in {"Fresh", "CancelMixed", "OwnResults"}) \/ (OMIT /\ t /\ (IF WIDE THEN inp \in {"OtherResults", "UncapResults", "OwnNoEntry"}
                                                    ELSE (~NARROW \/ inp = "OtherResults"))) THEN "omit" ELSE "refuse"
  ELSE \* Live, no terminal marker
     IF inp = "OwnResults" /\ own THEN "continue"
     ELSE IF STRIPLIVE /\ ~own THEN "omit"
     ELSE "refuse"

\* F3 lone test on what reaches the encoder: only a raw-emitting action keeps g in the items
Lone(act, inp) == act \in {"keep", "continue"} /\ g # "Completed" /\ inp # "OwnResults"

\* environment: the next input once the previous one was served
Env == /\ input = "none"
       /\ input' \in (IF g = "Live" /\ ~responded
                         THEN (IF owner THEN {"OwnResults", "Fresh"} ELSE {"Fresh"})
                         ELSE {"Fresh", "OtherResults"} \cup (IF UNCAP THEN {"UncapResults"} ELSE {})
                           \cup (IF OWNNOENTRY THEN {"OwnNoEntry"} ELSE {})
                           \cup (IF MIXED /\ term THEN {"MixedOwnNewer"} ELSE {}))
       /\ UNCHANGED <<g, term, owner, prim, latch, inView, out, lastAct, crashes, compacts, responded, omitted>>

\* kp-port-b cancel transition: the next user prompt on a live Committed tool_use primary abandons g
CancelOnPrompt == /\ input = "Fresh" /\ g = "Live" /\ owner /\ prim = "Committed"
                  /\ g' = "Abandoned" /\ term' = TRUE /\ input' = "CancelMixed"
                  /\ UNCHANGED <<owner, prim, latch, inView, out, lastAct, crashes, compacts, responded, omitted>>

Turn == /\ input # "none"
        /\ ~(input = "Fresh" /\ g = "Live" /\ owner /\ prim = "Committed")
        /\ IF latch
             THEN /\ out' = "sentInactive" /\ lastAct' = "inactive" /\ input' = "none"
                  /\ UNCHANGED <<g, term, latch, responded>>
             ELSE LET act == Planner(g, term, input, owner) IN
                  /\ lastAct' = act
                  /\ IF act = "refuse"
                       THEN IF FALLBACK
                              THEN /\ out' = "sentInactive" /\ input' = "none"
                                   /\ latch' = inView      \* Inactive send carrying Discovery latches
                                   /\ UNCHANGED <<g, term, responded>>
                              ELSE /\ out' = "refused" /\ UNCHANGED <<input, latch, g, term, responded>>
                     ELSE IF Lone(act, input)
                       THEN /\ out' = "fcc" /\ UNCHANGED <<input, latch, g, term, responded>>
                     ELSE /\ out' = "sent" /\ input' = "none" /\ UNCHANGED latch
                          /\ IF act = "continue"
                               THEN /\ responded' = TRUE
                                    /\ \E j \in (IF JOIN THEN {"Completed"} ELSE {"Completed", "Live"}) : g' = j   \* provider may join
                                    /\ UNCHANGED term
                               ELSE UNCHANGED <<g, term, responded>>
        /\ omitted' = (omitted \/ (lastAct' = "omit" /\ out' = "sent"))
        /\ UNCHANGED <<owner, prim, inView, crashes, compacts>>

\* restart: leases are gone (NativeActorState::default). load pass (mutations.rs:1420-1457, :761):
\* a Committed primary with Waiting clients is cancelled -> AbandonedPending + Cancelled terminal;
\* a Pending primary is untouched (cancel_target needs Committed, persistence.rs:3529-3542) unless BOOT
Crash == /\ crashes < MaxCrash
         /\ crashes' = crashes + 1 /\ owner' = FALSE
         /\ IF g = "Live" /\ (prim = "Committed" \/ (BOOT /\ prim = "Pending"))
              THEN /\ g' = "Abandoned" /\ term' = TRUE
              ELSE UNCHANGED <<g, term>>
         /\ prim' = IF BOOT /\ prim = "Pending" THEN "Rejected" ELSE prim
         /\ UNCHANGED <<input, latch, inView, out, lastAct, compacts, responded, omitted>>

\* compaction: ledger groups survive (links go SourceOnly); latch clears iff no Discovery survives
Compact == /\ compacts < MaxCompact
           /\ compacts' = compacts + 1
           /\ inView' \in {TRUE, FALSE}
           /\ latch' = (latch /\ inView')
           /\ UNCHANGED <<g, term, owner, prim, input, out, lastAct, crashes, responded, omitted>>

Next == Env \/ CancelOnPrompt \/ Turn \/ Crash \/ Compact
Spec == Init /\ [][Next]_vars
FairSpec == Spec /\ WF_vars(Turn) /\ WF_vars(CancelOnPrompt) /\ WF_vars(Env)
FairCompactSpec == FairSpec /\ WF_vars(Compact) /\ WF_vars(Crash)

TypeOK == g \in States /\ term \in BOOLEAN /\ input \in Inputs /\ prim \in {"Pending", "Committed", "Rejected"}
NoF3Refusal == out # "fcc"                         \* F3 never meets a raw-emitted lone stu
NoLiveReject == prim = "Rejected" => ~owner        \* boot never rejects an owned Pending (I2 core)
BootClean == (BOOT /\ crashes > 0) => prim # "Pending"   \* I1
\* apex: once g is out of a send it stays out, and a later round is not refused for g
NoRefuseAfterOmit == omitted => out # "refused"
Progress == [](input # "none" => <>(input = "none"))
\* witnesses (expected violated)
W_Omit == lastAct # "omit"
W_Refused == out # "refused"
W_Continue == lastAct # "continue"
W_OtherOmit == [][~(input = "OtherResults" /\ lastAct' = "omit" /\ out' = "sent" /\ input' = "none")]_vars
\* attribution: an omitting send never answers g's own response through an id the ledger cannot attribute
AttrSafe == [][~(input = "OwnNoEntry" /\ lastAct' = "omit" /\ out' = "sent" /\ input' = "none")]_vars
W_UncapOmit == [][~(input = "UncapResults" /\ lastAct' = "omit" /\ out' = "sent" /\ input' = "none")]_vars
W_MixedRefused == [][~(input = "MixedOwnNewer" /\ out' = "refused")]_vars
W_UncapRefused == [][~(input = "UncapResults" /\ out' = "refused" /\ out # "refused")]_vars
=============================================================================
