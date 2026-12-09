---- MODULE SpawnWake1 ----
\* #51 d65fb1fd1 (d): a wake of a completed child whose start flush is not acked.
\* Order in the code: spawn_session_actor installs R = prefix(P) through the guarded settle
\* (session/acp_session_impl/spawn.rs:1580-1583 -> :331-336 -> mutations.rs:234-252), then the
\* prompt is admitted behind a start gate (notification_drain.rs:433-465), then WakeStart is
\* persisted under WAKE_START_FLUSH_TIMEOUT (agent/subagent/handle_request.rs:2058-2092); on a
\* miss the wake aborts (:2093-2122): WakeAbort restores the prior summary bytes verbatim
\* (session/persistence.rs:2627-2635 -> summary_write.rs:413-423), the deferred start is settled
\* false, the release is dropped (the gated turn never runs) and the child is torn down.
\* P = the child's transcript, R = the reconciled prefix of P (system head, AGENTS reminder);
\* prefix is idempotent: prefix(R) = R. Vocabulary follows SpawnInstall.tla (gonly_sh plain guard).
EXTENDS Naturals
CONSTANTS ABORT,   \* "keep" (d65) | "restore" (unguarded write of P back) | "restore_g" (guarded
                   \*  plain replace of P) | "quarantine" (move the chat file aside)
          AUTH,    \* "none" | "head" (legacy head describing P) | "cmp" (compound authority on P)
          APPEND,  \* the admitted wake prompt reaches the chat file before the start ack (code: FALSE)
          IFAIL,   \* the guarded install may fail (WriteFailed: nothing written)
          FLUSHOK  \* the start flush may be acked (else it always times out)
VARIABLES ch, aimg, sum, mem, reg, runner, pc, wline, wedge
vars == <<ch, aimg, sum, mem, reg, runner, pc, wline, wedge>>

Init == ch = "P" /\ aimg = "P" /\ sum = "P" /\ mem = "P" /\ reg = "completed" /\ runner = FALSE
        /\ pc = "inst" /\ wline = FALSE /\ wedge = FALSE

\* the guarded settle: compound under cmp; the plain replace otherwise, refused under a legacy
\* head only while that head still describes the chat file (jsonl/mod.rs:2412-2453)
PlainOK == AUTH = "none" \/ (AUTH = "head" /\ aimg # ch)
Inst == pc = "inst" /\ pc' = "admit"
        /\ \/ /\ AUTH = "cmp" /\ ch' = "R" /\ aimg' = "R" /\ sum' = "R" /\ mem' = "R"
           \/ /\ PlainOK /\ ch' = "R" /\ sum' = "R" /\ mem' = "R" /\ UNCHANGED aimg
           \/ /\ AUTH = "head" /\ ~PlainOK /\ UNCHANGED <<ch, aimg, sum, mem>>
           \/ /\ IFAIL /\ UNCHANGED <<ch, aimg, sum, mem>>
        /\ UNCHANGED <<reg, runner, wline, wedge>>
Admit == pc = "admit" /\ pc' = "flush" /\ wline' = APPEND
         /\ UNCHANGED <<ch, aimg, sum, mem, reg, runner, wedge>>
FlushAck == pc = "flush" /\ FLUSHOK /\ pc' = "running" /\ runner' = TRUE /\ reg' = "running"
            /\ UNCHANGED <<ch, aimg, sum, mem, wline, wedge>>
\* the abort: summary bytes back to P's, registry back to Completed, no runner
FlushMiss == pc = "flush" /\ pc' = "aborted" /\ sum' = "P" /\ reg' = "completed" /\ runner' = FALSE
             /\ (CASE ABORT = "keep" -> UNCHANGED <<ch, aimg>>
                  [] ABORT = "restore" -> ch' = "P" /\ UNCHANGED aimg
                  [] ABORT = "restore_g" -> (IF AUTH = "cmp" \/ (AUTH = "head" /\ aimg = ch)
                                             THEN UNCHANGED <<ch, aimg>> ELSE ch' = "P" /\ UNCHANGED aimg)
                  [] ABORT = "quarantine" -> ch' = "Q" /\ UNCHANGED aimg)
             /\ UNCHANGED <<mem, wline, wedge>>
\* a later resume loads the chat file; a compound authority that does not describe it fails the
\* load's generation/history check and every later compound refuses (wedge); then the next wake
\* installs prefix(ch) through the same guarded settle
Reload == pc = "aborted" /\ pc' = "reloaded" /\ mem' = ch
          /\ wedge' = (AUTH = "cmp" /\ aimg # ch)
          /\ UNCHANGED <<ch, aimg, sum, reg, runner, wline>>
Rewake == pc = "reloaded" /\ ~wedge /\ ch # "Q" /\ pc' = "rewoken"
          /\ (IF AUTH = "cmp" THEN ch' = "R" /\ aimg' = "R" /\ sum' = "R" /\ mem' = "R"
             ELSE IF AUTH = "none" \/ aimg # ch
                  THEN ch' = "R" /\ sum' = "R" /\ mem' = "R" /\ UNCHANGED aimg
                  ELSE UNCHANGED <<ch, aimg, sum, mem>>)
          /\ UNCHANGED <<reg, runner, wline, wedge>>
Done == pc \in {"running", "rewoken"} \/ (pc = "reloaded" /\ (wedge \/ ch = "Q"))
Next == Inst \/ Admit \/ FlushAck \/ FlushMiss \/ Reload \/ Rewake \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Inst \/ Admit \/ FlushAck \/ FlushMiss \/ Reload \/ Rewake)

\* SpawnInstall's fail-closed properties, carried through the abort and a later resume
NoLostUpdate == AUTH = "cmp" => ch \in {aimg, "Q"}
NoWedge == ~wedge
NoResurrect == /\ ~(reg = "running" /\ ~runner)
               /\ (pc \in {"reloaded", "rewoken"} => ~wline)   \* the aborted prompt never reappears
NoTranscriptLoss == ch # "Q"
\* the chat file after an abort is P or prefix(P) = R: the history a successful wake would also load
AbortHistoryEquivalent == pc = "aborted" => ch \in {"P", "R"}
\* diagnostics: the current test's byte-equality assert, and summary counters vs the chat file
TestChatUnchanged == pc = "aborted" => ch = "P"
SummaryAgree == pc = "aborted" => sum = ch
Safety == NoLostUpdate /\ NoWedge /\ NoResurrect /\ NoTranscriptLoss /\ AbortHistoryEquivalent
WakeSettles == <>Done
====
