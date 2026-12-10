------------------------------ MODULE SpawnInstall ------------------------------
(* kp-wedge (c), PR #51 @5db9d189: the spawn install (spawn.rs:329-341). The spawn-phase prefix
   of WedgeFix/SplitBoot, in their vocabulary (ch, mem, ck, auth); standalone because the
   history values differ: "L" = the loaded history, "R" = the reconciled one the prefix build
   makes from it (install_system_prompt, memory section, AGENTS.md; spawn.rs:1531-1558).
   Memory starts at L (ChatStateActor::spawn_with_pruning(conversation.clone()), spawn.rs:742);
   the actor bootstraps first (actor/mod.rs:307, reading disk through the persistence FIFO);
   every command is followed by settle_native_rewrite (actor/mod.rs:321-323).
   The legacy snapshot (enqueue_guarded_legacy_replace, persistence.rs:3957-3984) only enqueues;
   the persistence actor writes R only when no native control file exists
   (guarded_legacy_replace, jsonl/mod.rs:2936-2975), and nobody learns which happened.
   SHAPE: "old"    snapshot + replace_conversation (before #51)
          "el"     snapshot + install_conversation_unpersisted (#51 ccc112e8)
          "guarded" snapshot + replace_conversation_guarded (HL's ruling as EL tried it)
          "gonly"  replace_conversation_guarded alone, no snapshot
          "gonly_el" gonly with f0d39687's plain guard (refuse under a head unless memory knows
                   a checkpoint; in this model the plain branch always has ck = "none")
          "gonly_sh" gonly with the storage-side plain guard of ef8ae584a (77fabd34, formal's
                   stalehead): refused under a head only while its checkpoint still describes the
                   chat file (legacy_head_describes_chat, jsonl/mod.rs:3751-3773)
          "acked"  snapshot with a written/skipped reply; written -> unpersisted install,
                   otherwise replace_conversation_guarded
          "idem"   snapshot + guarded settle whose plain path accepts chat = after as applied
   FB (FIFO unreachable): "plain" (#51: replace_conversation) | "none" (memory keeps L) |
          "guarded" (replace_conversation_guarded) | "fail" (the spawn fails)
   FIFO: "ok" | "unreg" (actor alive, registration gone: a second actor for the same session id
          replaced it and exited) | "dead" (no actor: nothing reaches disk) *)
EXTENDS Naturals
CONSTANTS SHAPE, FB, AUTH, FIFO, BOOTFAIL, SNAPFAIL, MaxCrash
VARIABLES ch, auth, aimg, mem, ck, pc, q, res, pw, intent, ug, wedge, crash
vars == <<ch, auth, aimg, mem, ck, pc, q, res, pw, intent, ug, wedge, crash>>

Snapshots == SHAPE \in {"old", "el", "guarded", "acked", "idem"}
Reach == FIFO = "ok"
Lands == FIFO # "dead"          \* a message on this actor's own FIFO reaches disk

TypeOK == ch \in {"L", "R"} /\ auth \in {"none", "head", "cmp"} /\ aimg \in {"L", "R"}
          /\ mem \in {"L", "R"} /\ ck \in {"none", "L", "R"}
          /\ pc \in {"boot", "snap", "inst", "settle", "done", "failed"}
          /\ res \in {"none", "written", "skipped", "failed"}

Init == ch = "L" /\ auth = AUTH /\ aimg = "L" /\ mem = "L" /\ ck = "none" /\ pc = "boot"
        /\ q = FALSE /\ res = "none" /\ pw = FALSE /\ intent = FALSE /\ ug = FALSE
        /\ wedge = FALSE /\ crash = 0

\* bootstrap_native_history (mutations.rs:481-528): the checkpoint memory knows, or none on a timeout
Boot == pc = "boot" /\ pc' = "snap"
        /\ \/ ck' = (IF auth = "none" \/ ~Lands THEN "none" ELSE aimg)
           \/ BOOTFAIL /\ ck' = "none"
        /\ UNCHANGED <<ch, auth, aimg, mem, q, res, pw, intent, ug, wedge, crash>>

Snap == pc = "snap" /\ pc' = "inst"
        /\ (IF Snapshots /\ Reach THEN q' = TRUE /\ res' = "none" ELSE UNCHANGED <<q, res>>)
        /\ UNCHANGED <<ch, auth, aimg, mem, ck, pw, intent, ug, wedge, crash>>

\* the persistence actor runs the guarded legacy snapshot
PExec == q /\ q' = FALSE
         /\ \/ /\ auth = "none" /\ ch' = "R" /\ res' = "written"
            \/ /\ auth # "none" /\ UNCHANGED ch /\ res' = "skipped"
            \/ /\ SNAPFAIL /\ UNCHANGED ch /\ res' = "failed"
         /\ UNCHANGED <<auth, aimg, mem, ck, pc, pw, intent, ug, wedge, crash>>

Fallback ==
  CASE FB = "plain"   -> (mem' = "R" /\ pw' = Lands /\ intent' = FALSE /\ pc' = "done")
    [] FB = "none"    -> (UNCHANGED <<mem, pw, intent>> /\ pc' = "done")
    [] FB = "guarded" -> (intent' = TRUE /\ UNCHANGED <<mem, pw>> /\ pc' = "settle")
    [] FB = "fail"    -> (UNCHANGED <<mem, pw, intent>> /\ pc' = "failed")

Inst == pc = "inst" /\
  /\ (SHAPE = "acked" /\ Reach) => (~q /\ res # "none")
  /\ (IF Snapshots /\ ~Reach THEN Fallback
     ELSE CASE SHAPE = "old"   -> mem' = "R" /\ pw' = Lands /\ pc' = "done" /\ UNCHANGED intent
            [] SHAPE = "el"    -> mem' = "R" /\ pc' = "done" /\ UNCHANGED <<pw, intent>>
            [] SHAPE = "acked" -> (IF res = "written" THEN mem' = "R" /\ pc' = "done" /\ UNCHANGED <<pw, intent>>
                                   ELSE intent' = TRUE /\ pc' = "settle" /\ UNCHANGED <<mem, pw>>)
            [] OTHER           -> intent' = TRUE /\ pc' = "settle" /\ UNCHANGED <<mem, pw>>)
  /\ UNCHANGED <<ch, auth, aimg, ck, q, res, ug, wedge, crash>>

\* the ordinary replace_conversation write (ReplaceChatHistory -> write_jsonl): no before check,
\* no compound refusal (s3_before_ordinary lets it through)
PlainWrite == pw /\ ~q /\ pw' = FALSE /\ ch' = "R"
              /\ ug' = (ug \/ auth = "cmp") /\ wedge' = (wedge \/ auth = "head")
              /\ UNCHANGED <<auth, aimg, mem, ck, pc, q, res, intent, crash>>

\* settle_native_rewrite (mutations.rs:284-): before = memory; runs after the FIFO's earlier messages
Settle == pc = "settle" /\ intent /\ ~q /\ intent' = FALSE /\ pc' = "done"
  /\ (IF ~Lands THEN UNCHANGED <<ch, auth, aimg, mem, ck, wedge>>   \* the read times out: deferred
     ELSE IF ck # "none"
     THEN \* compound (or B_anchor's first compound): CAS on the authority memory knows
          IF aimg = ck /\ ch = mem /\ ck = mem
          THEN ch' = "R" /\ aimg' = "R" /\ auth' = "cmp" /\ mem' = "R" /\ ck' = "R" /\ UNCHANGED wedge
          ELSE UNCHANGED <<ch, auth, aimg, mem, ck, wedge>>
     ELSE \* the guarded plain replace (#48): refused under a compound authority, checks before
          \* gonly_el (#51 f0d39687): also refused under a head when memory knows no checkpoint
          IF auth = "cmp" \/ (SHAPE = "gonly_el" /\ auth = "head")
             \/ (SHAPE = "gonly_sh" /\ auth = "head" /\ aimg = ch) THEN UNCHANGED <<ch, auth, aimg, mem, ck, wedge>>
          ELSE IF ch = mem
          THEN ch' = "R" /\ mem' = "R" /\ wedge' = (wedge \/ (auth = "head" /\ (SHAPE # "gonly_sh" \/ aimg = ch)))
               /\ UNCHANGED <<auth, aimg, ck>>
          ELSE IF SHAPE = "idem" /\ ch = "R"
          THEN mem' = "R" /\ UNCHANGED <<ch, auth, aimg, ck, wedge>>
          ELSE UNCHANGED <<ch, auth, aimg, mem, ck, wedge>>)
  /\ UNCHANGED <<q, res, pw, ug, crash>>

\* a crash anywhere: queued messages and memory are lost; the spawn runs again from disk
Crash == crash < MaxCrash /\ crash' = crash + 1 /\ pc \notin {"done", "failed"}
         /\ mem' = ch /\ ck' = "none" /\ pc' = "boot" /\ q' = FALSE /\ res' = "none"
         /\ pw' = FALSE /\ intent' = FALSE
         /\ UNCHANGED <<ch, auth, aimg, ug, wedge>>

Next == Boot \/ Snap \/ PExec \/ Inst \/ PlainWrite \/ Settle \/ Crash
Spec == Init /\ [][Next]_vars /\ WF_vars(Boot) /\ WF_vars(Snap) /\ WF_vars(PExec) /\ WF_vars(Inst)
        /\ WF_vars(PlainWrite) /\ WF_vars(Settle)

Quiet == pc \in {"done", "failed"} /\ ~q /\ ~pw /\ ~intent
\* memory and the chat file agree once the spawn and its writes are done
MemChatAgree == (Quiet /\ pc = "done") => mem = ch
\* no ordinary (unguarded) write of the chat file beside a compound authority
NoUnguardedUnderCompound == ~ug
\* the chat file is the compound authority's after image (WedgeFix NoLostUpdate, disk side)
NoLostUpdate == auth = "cmp" => ch = aimg
\* memory is the history its checkpoint describes, so native turns are not refused StaleHistory
NativeUsable == (Quiet /\ pc = "done" /\ ck # "none") => ck = mem
\* no plain write beside a non-compound checkpoint (the WedgeFix wedge)
NoWedge == ~wedge
\* the spawn ends, and ends with memory = disk
SpawnSettles == <>[](Quiet /\ (pc = "done" => mem = ch))
\* the reconciled history reaches both memory and disk (healthy rows)
ReconcileApplied == <>[](mem = "R" /\ ch = "R")
==============================================================================
