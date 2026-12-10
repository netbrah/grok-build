---- MODULE SpawnWakeN ----
\* Ruling A recheck for 78146120c: SpawnWakeD plus the summary's update counter.
\* ul: updates.jsonl line count (P = prior, W = prior + the wake's own prompt update).
\* nm: summary.json num_messages. The wake's prompt update may reach updates.jsonl at any
\* point before the abort (cargo probe at 85afa10b8: CREJ and ILATE both 3 -> 4 lines).
\* RECOUNT: restore_wake_fields sets num_messages to the updates.jsonl count under the lock
\* (summary_write.rs restore_wake_fields + count_updates_lines, 78146120c); FALSE = restore the
\* prior value (85afa10b8). WFIELDS = FALSE restores the whole prior summary bytes (nm back to P).
\* A crash writes no summary; live persistence keeps nm with ul.
EXTENDS Naturals
CONSTANTS ABORT, AUTH, APPEND, IFAIL, FLUSHOK, CRASH, ILATE, WFIELDS, CREJ, RAW, RECOUNT
VARIABLES ch, aimg, sum, mem, reg, runner, pc, wline, wedge, com, used, ul, nm
D == INSTANCE SpawnWakeD
dvars == <<ch, aimg, sum, mem, reg, runner, pc, wline, wedge, com, used>>
nvars == <<dvars, ul, nm>>
Restore(u) == IF WFIELDS /\ RECOUNT THEN u ELSE "P"
NumStep ==
  IF pc # "aborted" /\ pc' = "aborted"
  THEN /\ ul' \in {"P", "W"}
       /\ nm' \in (CASE pc = "admit" -> {ul'}                 \* only Crash: no summary write
                       [] pc = "flush" -> {Restore(ul'), ul'}    \* FlushMiss or Crash
                       [] OTHER -> {Restore(ul')})               \* DInst IFAIL/ILATE, CommitReject
  ELSE UNCHANGED <<ul, nm>>
Init == D!Init /\ ul = "P" /\ nm = "P"
Next == D!Next /\ NumStep
Spec == Init /\ [][Next]_nvars
TypeOK == ul \in {"P", "W"} /\ nm \in {"P", "W"}
CountAgree == pc = "aborted" => nm = ul
SummaryAgree == D!SummaryAgree
Safety == D!Safety
====
