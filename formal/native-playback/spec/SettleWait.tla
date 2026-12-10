---- MODULE SettleWait ----
\* #51 d65fb1fd1 (b1): the in-actor settle wait. One chat-state actor (actor/mod.rs:471-492 run,
\* :495-502 handle_command prelude), its strip/compaction arms (:906-914, :936-957), the settle
\* (mutations.rs:418-582) and the reconcile it may run (actor/mod.rs:1479-1610). Every wait the
\* actor makes is one persistence oneshot under a 5 s timeout, so one wait = one unit. The
\* persistence worker (session/persistence.rs:2157-2306) never needs the actor; it may stall.
\* Checks: Bounded (waits per command <= B), NoDeadlock (TLC), ReplyAnswered (every caller's
\* rx.await, handle.rs:703-721, ends).
EXTENDS Naturals, Sequences, FiniteSets
CONSTANTS SCEN,      \* "strip_read" | "compact_strip_read" | "strip3_read"
          COMP,      \* native_rewrites_are_compound (mutations.rs:451 read first) vs plain
          PPROJ,     \* a landed projection is pending (reconcile on a differing read, :471-503)
          CACK,      \* a cancel ack is queued (handle_command prelude :496-498)
          DISK,      \* rewrites_settle() false: off-actor Disk ack via tokio::spawn (mutations.rs:372-381)
          STALL,     \* the persistence worker may stall forever inside a storage call
          CANCEL,    \* the cancellation token may fire (checked only between commands, :474-478)
          B          \* claimed bound on waits per command (5 s each)

Kinds == CASE SCEN = "strip_read" -> <<"strip","read">>
           [] SCEN = "compact_strip_read" -> <<"compact","strip","read">>
           [] SCEN = "strip3_read" -> <<"strip","strip","strip","read">>
N == Len(Kinds)
Ids == 1..N
VARIABLES q, cur, ph, w, maxw, rc, pp, ca, ans, spawned, stalled, tok, alive
vars == <<q, cur, ph, w, maxw, rc, pp, ca, ans, spawned, stalled, tok, alive>>

Init == /\ q = [i \in 1..N |-> i] /\ cur = 0 /\ ph = "idle" /\ w = 0 /\ maxw = 0
        /\ rc = FALSE /\ pp = PPROJ /\ ca = CACK /\ ans = [i \in Ids |-> "none"]
        /\ spawned = {} /\ stalled = FALSE /\ tok = FALSE /\ alive = TRUE

K(i) == Kinds[i]
First(i) == IF K(i) = "read" THEN "reply" ELSE IF COMP THEN "read" ELSE "persist"
Res == {"applied","failed","indet"}

Start == /\ alive /\ ph = "idle" /\ q # <<>> /\ ~tok
         /\ cur' = Head(q) /\ q' = Tail(q) /\ w' = 0 /\ rc' = FALSE
         /\ IF DISK /\ K(Head(q)) # "read"
              THEN /\ spawned' = spawned \cup {Head(q)} /\ ph' = "idle" /\ UNCHANGED ca
              ELSE /\ ph' = (IF ca THEN "cack" ELSE First(Head(q))) /\ UNCHANGED <<spawned, ca>>
         /\ UNCHANGED <<maxw, pp, ans, stalled, tok, alive>>

\* one actor wait: reply or 5 s timeout; a stalled worker only ever times out
WaitStep(next) == /\ w' = w + 1 /\ ph' = next
Fin(r) == /\ ans' = [ans EXCEPT ![cur] = r] /\ ph' = "idle" /\ maxw' = (IF w > maxw THEN w ELSE maxw)
          /\ cur' = 0

CAck == /\ ph = "cack" /\ ca' = FALSE /\ WaitStep(First(cur))
        /\ UNCHANGED <<q, cur, maxw, rc, pp, ans, spawned, stalled, tok, alive>>
\* mutations.rs:451-465 read; :466-503 differing checkpoint; known -> prepare -> persist
ReadOK == /\ ph = "read" /\ ~stalled /\ WaitStep("persist")
          /\ UNCHANGED <<q, cur, maxw, rc, pp, ca, ans, spawned, stalled, tok, alive>>
ReadDiffers == /\ ph = "read" /\ ~stalled /\ pp /\ ~rc /\ rc' = TRUE
               /\ \E n \in {"rec_ack","rec_mread"} : WaitStep(n)
               /\ UNCHANGED <<q, cur, maxw, pp, ca, ans, spawned, stalled, tok, alive>>
ReadFail == /\ ph = "read" /\ WaitStep("fail")
            /\ UNCHANGED <<q, cur, maxw, rc, pp, ca, ans, spawned, stalled, tok, alive>>
\* reconcile_native_projection (actor/mod.rs:1479-1530): reconcile_ack, or the moved path's
\* reconcile_moved_read (+ reconcile_moved_disk_read). Only a compaction intent retries (:478-497).
RecEnd(ok) == IF ok /\ K(cur) = "compact" THEN /\ pp' = FALSE /\ "read" = "read" ELSE UNCHANGED pp
RecNext(ok) == IF ok /\ K(cur) = "compact" THEN "read" ELSE "fail"
RecAck == /\ ph = "rec_ack" /\ \E ok \in IF stalled THEN {FALSE} ELSE BOOLEAN :
              /\ WaitStep(RecNext(ok)) /\ RecEnd(ok)
          /\ UNCHANGED <<q, cur, maxw, rc, ca, ans, spawned, stalled, tok, alive>>
RecMRead == /\ ph = "rec_mread" /\ \E n \in IF stalled THEN {"fail"} ELSE {"adopt","rec_dread","fail"} :
               IF n = "adopt" THEN /\ WaitStep(RecNext(TRUE)) /\ RecEnd(TRUE)
               ELSE /\ WaitStep(n) /\ UNCHANGED pp
            /\ UNCHANGED <<q, cur, maxw, rc, ca, ans, spawned, stalled, tok, alive>>
RecDRead == /\ ph = "rec_dread" /\ \E ok \in IF stalled THEN {FALSE} ELSE BOOLEAN :
               /\ WaitStep(RecNext(ok)) /\ RecEnd(ok)
            /\ UNCHANGED <<q, cur, maxw, rc, ca, ans, spawned, stalled, tok, alive>>
\* :547-552 persist (5 s); ack -> applied, StaleHistory -> failed, else native_rewrite_landed
Persist == /\ ph = "persist" /\ \E n \in IF stalled THEN {"landed"} ELSE {"applied","fail","landed"} : WaitStep(n)
           /\ UNCHANGED <<q, cur, maxw, rc, pp, ca, ans, spawned, stalled, tok, alive>>
\* :586-599 landed read (5 s): yes / no / unknown -> Indeterminate
Landed == /\ ph = "landed" /\ \E n \in IF stalled THEN {"indet"} ELSE {"applied","fail","indet"} : WaitStep(n)
          /\ UNCHANGED <<q, cur, maxw, rc, pp, ca, ans, spawned, stalled, tok, alive>>
Reply == /\ ph \in {"reply","applied","fail","indet"}
         /\ Fin(CASE ph = "reply" -> "applied" [] ph = "applied" -> "applied"
                  [] ph = "fail" -> "failed" [] ph = "indet" -> "indet")
         /\ UNCHANGED <<q, w, rc, pp, ca, spawned, stalled, tok, alive>>
\* the spawned Disk task (mutations.rs:372-381) answers only when the worker acks
DiskAck == /\ \E i \in spawned : /\ ~stalled /\ ans' = [ans EXCEPT ![i] = "applied"] /\ spawned' = spawned \ {i}
           /\ UNCHANGED <<q, cur, ph, w, maxw, rc, pp, ca, stalled, tok, alive>>
Stall == /\ STALL /\ ~stalled /\ stalled' = TRUE
         /\ UNCHANGED <<q, cur, ph, w, maxw, rc, pp, ca, ans, spawned, tok, alive>>
Cancel == /\ CANCEL /\ ~tok /\ tok' = TRUE
          /\ UNCHANGED <<q, cur, ph, w, maxw, rc, pp, ca, ans, spawned, stalled, alive>>
\* select! sees the token only between commands; dropping the mailbox drops every queued
\* sender, so those callers get ActorUnavailable (handle.rs:713-718)
Exit == /\ alive /\ tok /\ ph = "idle" /\ alive' = FALSE /\ q' = <<>>
        /\ ans' = [i \in Ids |-> IF \E k \in 1..Len(q) : q[k] = i THEN "unavail" ELSE ans[i]]
        /\ UNCHANGED <<cur, ph, w, maxw, rc, pp, ca, spawned, stalled, tok>>
Done == /\ ph = "idle" /\ (q = <<>> \/ ~alive) /\ spawned = {} /\ UNCHANGED vars
Next == Start \/ CAck \/ ReadOK \/ ReadDiffers \/ ReadFail \/ RecAck \/ RecMRead \/ RecDRead
        \/ Persist \/ Landed \/ Reply \/ DiskAck \/ Stall \/ Cancel \/ Exit \/ Done
Spec == Init /\ [][Next]_vars /\ WF_vars(Start \/ CAck \/ ReadOK \/ ReadDiffers \/ ReadFail \/ RecAck
        \/ RecMRead \/ RecDRead \/ Persist \/ Landed \/ Reply \/ Exit) /\ WF_vars(DiskAck)

Bounded == w <= B
ReplyAnswered == \A i \in Ids : <>(ans[i] # "none")
====
