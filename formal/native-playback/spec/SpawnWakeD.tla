---- MODULE SpawnWakeD ----
\* #51 5b3d0d73b: SpawnWake v2 plus the shipped defer (46632f99) failure shapes. ILATE: the deferred
\* install's ack is false while the write is still queued (persist and landed read both time out,
\* mutations.rs:552-576 -> 588-599: Indeterminate, `false`), the wake aborts (handle_request.rs:
\* 2095-2124) and the write lands later on the same persistence FIFO, before WakeAbort.
\* WFIELDS: WakeAbort restores only the wake fields (FALSE = the whole prior summary, as shipped,
\* persistence.rs WakeAbort -> summary_write). A failed deferred install un-commits the start (com).
\* v2 header follows.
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
                   \*  plain replace of P) | "restore_s" (HL: P back as a NativeRewriteIntent through
                   \*  the settle, compound under cmp) | "quarantine" (move the chat file aside) |
                   \*  "defer" (option 3: install only after the start flush is acked, before release)
          AUTH,    \* "none" | "head" (legacy head describing P) | "cmp" (compound authority on P)
          APPEND,  \* the admitted wake prompt reaches the chat file before the start ack (code: FALSE)
          IFAIL,   \* the guarded install may fail (WriteFailed: nothing written)
          FLUSHOK, \* the start flush may be acked (else it always times out)
          CRASH,   \* the process may die after the install and before the wake commits or aborts
          ILATE,   \* the deferred install may be Indeterminate and land after the abort decision
          WFIELDS, \* WakeAbort restores only the wake fields
          CREJ,    \* the deferred start's registry commit is rejected after the install landed
                   \*  (handle_request.rs:2162-2171: settle_deferred_start(true) false ->
                   \*  restore_wake_after_teardown, release dropped)
          RAW      \* a later reopen may load the chat file as is (no prefix rebuild) before any
                   \*  new publication (HL: a resume/reload of the aborted child)
VARIABLES ch, aimg, sum, mem, reg, runner, pc, wline, wedge, com, used
vars == <<ch, aimg, sum, mem, reg, runner, pc, wline, wedge, com, used>>

Init == ch = "P" /\ aimg = "P" /\ sum = "P" /\ mem = "P" /\ reg = "completed" /\ runner = FALSE
        /\ pc = (IF ABORT = "defer" THEN "admit" ELSE "inst") /\ wline = FALSE /\ wedge = FALSE
        /\ com = FALSE /\ used = FALSE

\* the guarded settle: compound under cmp; the plain replace otherwise, refused under a legacy
\* head only while that head still describes the chat file (jsonl/mod.rs:2412-2453)
PlainOK == AUTH = "none" \/ (AUTH = "head" /\ aimg # ch)
Install == \/ /\ AUTH = "cmp" /\ ch' = "R" /\ aimg' = "R" /\ sum' = "R" /\ mem' = "R"
           \/ /\ PlainOK /\ ch' = "R" /\ sum' = "R" /\ mem' = "R" /\ UNCHANGED aimg
           \/ /\ AUTH = "head" /\ ~PlainOK /\ UNCHANGED <<ch, aimg, sum, mem>>
Inst == pc = "inst" /\ pc' = "admit"
        /\ (Install \/ (IFAIL /\ UNCHANGED <<ch, aimg, sum, mem>>))
        /\ UNCHANGED <<reg, runner, wline, wedge, com, used>>
\* option 3: the install runs after the start flush is acked and before the gated turn is released;
\* a failed install then aborts the committed start (summary back to P, nothing else written)
DInst == pc = "postflush" /\ ABORT = "defer"
         /\ \/ /\ Install /\ pc' = "running" /\ runner' = TRUE /\ reg' = "running" /\ UNCHANGED com
            \/ /\ IFAIL /\ pc' = "aborted" /\ sum' = "P" /\ com' = FALSE /\ UNCHANGED <<ch, aimg, mem, runner, reg>>
            \/ /\ ILATE /\ pc' = "aborted" /\ com' = FALSE /\ UNCHANGED <<mem, runner, reg>>
               /\ \/ /\ AUTH = "cmp" /\ ch' = "R" /\ aimg' = "R" /\ sum' = (IF WFIELDS THEN "R" ELSE "P")
                  \/ /\ PlainOK /\ ch' = "R" /\ UNCHANGED aimg /\ sum' = (IF WFIELDS THEN "R" ELSE "P")
                  \/ /\ UNCHANGED <<ch, aimg>> /\ sum' = "P"
         /\ UNCHANGED <<wline, wedge, used>>
\* the start commit is rejected after a landed deferred install: teardown restores the wake
CommitReject == CREJ /\ ABORT = "defer" /\ pc = "running" /\ runner /\ pc' = "aborted" /\ com' = FALSE
                /\ runner' = FALSE /\ reg' = "completed" /\ sum' = (IF WFIELDS THEN sum ELSE "P")
                /\ UNCHANGED <<ch, aimg, mem, wline, wedge, used>>
Admit == pc = "admit" /\ pc' = "flush" /\ wline' = APPEND
         /\ UNCHANGED <<ch, aimg, sum, mem, reg, runner, wedge, com, used>>
\* the start commits (WakeStart durable); the publication follows it
FlushAck == pc = "flush" /\ FLUSHOK /\ com' = TRUE
            /\ (IF ABORT = "defer" THEN pc' = "postflush" /\ UNCHANGED <<runner, reg>>
                ELSE pc' = "running" /\ runner' = TRUE /\ reg' = "running")
            /\ UNCHANGED <<ch, aimg, sum, mem, wline, wedge, used>>
\* the process dies with the wake neither committed nor aborted: no abort write runs
Crash == CRASH /\ pc \in {"admit", "flush"} /\ pc' = "aborted"
         /\ UNCHANGED <<ch, aimg, sum, mem, reg, runner, wline, wedge, com, used>>
\* the abort: summary bytes back to P's, registry back to Completed, no runner
FlushMiss == pc = "flush" /\ pc' = "aborted" /\ sum' = "P" /\ reg' = "completed" /\ runner' = FALSE
             /\ (CASE ABORT = "keep" -> UNCHANGED <<ch, aimg>>
                  [] ABORT = "restore" -> ch' = "P" /\ UNCHANGED aimg
                  [] ABORT = "restore_g" -> (IF AUTH = "cmp" \/ (AUTH = "head" /\ aimg = ch)
                                             THEN UNCHANGED <<ch, aimg>> ELSE ch' = "P" /\ UNCHANGED aimg)
                  [] ABORT = "restore_s" ->
                       \/ /\ AUTH = "cmp" /\ ch' = "P" /\ aimg' = "P"
                       \/ /\ AUTH # "cmp" /\ (AUTH = "none" \/ aimg # ch) /\ ch' = "P" /\ UNCHANGED aimg
                       \/ /\ AUTH = "head" /\ aimg = ch /\ UNCHANGED <<ch, aimg>>
                       \/ /\ IFAIL /\ UNCHANGED <<ch, aimg>>
                  [] ABORT = "quarantine" -> ch' = "Q" /\ UNCHANGED aimg
                  [] ABORT = "defer" -> UNCHANGED <<ch, aimg>>)
             /\ UNCHANGED <<mem, wline, wedge, com, used>>
\* a later resume loads the chat file; a compound authority that does not describe it fails the
\* load's generation/history check and every later compound refuses (wedge); then the next wake
\* installs prefix(ch) through the same guarded settle
Reload == pc = "aborted" /\ pc' = "reloaded" /\ mem' = ch
          /\ wedge' = (AUTH = "cmp" /\ aimg # ch)
          /\ UNCHANGED <<ch, aimg, sum, reg, runner, wline, com, used>>
\* a reopen that loads the chat file as is: the prefix on disk is used; it must be a committed one
RawReopen == RAW /\ pc = "aborted" /\ pc' = "reloaded" /\ mem' = ch
             /\ used' = (ch = "R" /\ ~com /\ ch # "P")
             /\ wedge' = (AUTH = "cmp" /\ aimg # ch)
             /\ UNCHANGED <<ch, aimg, sum, reg, runner, wline, com>>
Rewake == pc = "reloaded" /\ ~wedge /\ ch # "Q" /\ pc' = "rewoken"
          /\ (IF AUTH = "cmp" THEN ch' = "R" /\ aimg' = "R" /\ sum' = "R" /\ mem' = "R"
             ELSE IF AUTH = "none" \/ aimg # ch
                  THEN ch' = "R" /\ sum' = "R" /\ mem' = "R" /\ UNCHANGED aimg
                  ELSE UNCHANGED <<ch, aimg, sum, mem>>)
          /\ UNCHANGED <<reg, runner, wline, wedge, com, used>>
Done == pc \in {"running", "rewoken"} \/ (pc = "reloaded" /\ (wedge \/ ch = "Q"))
Next == Inst \/ DInst \/ CommitReject \/ Admit \/ FlushAck \/ FlushMiss \/ Crash \/ Reload \/ RawReopen \/ Rewake \/ (Done /\ UNCHANGED vars)
Spec == Init /\ [][Next]_vars /\ WF_vars(Inst \/ DInst \/ Admit \/ FlushAck \/ FlushMiss \/ Reload \/ Rewake)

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
\* HL: the spawn prefix of a wake that never committed is never used by a later reopen
NoUnpublishedPrefix == ~used
Safety == NoLostUpdate /\ NoWedge /\ NoResurrect /\ NoTranscriptLoss /\ AbortHistoryEquivalent
WakeSettles == <>Done
====
