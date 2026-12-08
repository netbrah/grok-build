---------------------------- MODULE ReconcileReg ----------------------------
(* Registration after a refused turn, apex add40. Extends Reconcile (unchanged, its RC/XC/RW *)
(* cfgs and counts stay as committed) with the disk native checkpoint, the registration    *)
(* read and memory check, read failures, prefix rewrites by kind, and two resolutions.     *)
(* Cites path:line@6927f506 under crates/codegen/; feat/native-playback tip 58dc9ba7 only   *)
(* changes turn.rs:3222-3249 (n9 vote), so turn.rs cites after :3249 are -11 at the tip    *)
(* (registration :3269 -> :3258), everything else is unchanged.                             *)
(*  registration (actor/mod.rs:1229-1301): reconcile (:1257), then read_native_history with *)
(*    a 5s actor timeout (:1258-1264), then checkpoint.matches_history(memory) (:1268-1270),*)
(*    then the read checkpoint is installed (:1271-1272); any Err -> owner_refused          *)
(*    (turn.rs:3270-3273), the turn fails, pending is untouched                             *)
(*  read_native_history (jsonl/mod.rs:1905-1946): HistoryIoLocks "read", 1000 ms deadline   *)
(*    (:1918-1923) -> s3_recover_selected (:4434-4437); lock TimedOut -> Indeterminate,     *)
(*    recovery refusal -> io InvalidData -> Persistence (native_io_error :3502-3511); then  *)
(*    matches_history(chat file) (:1930-1932) -> prefix + view_digest check               *)
(*    (persistence.rs:2714-2748) -> StaleHistory. NativeRead = {lineage, checkpoint}, no    *)
(*    items (persistence.rs:129-133)                                                        *)
(*  reload_native_history_from_disk (actor/mod.rs:1205-1226) = the same read, then sets     *)
(*    native.lineage and native.checkpoint only; memory is not touched                      *)
(*  the worker is serial (persistence.rs:2124, :2249-2256) and ReadNativeHistory is one of  *)
(*    its messages (:2245-2248): a read queued behind the late write cannot meet that write *)
(*    on the 1000 ms lock; it waits in the queue and the actor's 5s timeout fires instead   *)
(*  nothing updates the disk checkpoint on a rewrite: replace_conversation only bumps       *)
(*    history_revision (mutations.rs:1441); rewrite_history replaces the chat file only     *)
(*    (:131-136); checkpoint boundaries are set only by commits (persistence.rs:3256, 4325) *)
(*  prefix rewrites before registration (all via replace_history, fire-and-forget):         *)
(*    compact: turn.rs:2854 (model switch), :3116 (pre-sampling), replace_conversation      *)
(*    prune:   push_user_message -> prune_retained_conversation (mutations.rs:1206, :1237), *)
(*             after the append (:1203-1205), RetainedPrune -> replace_history (:134-135)   *)
(*    pop:     pop_stranded_continue_reminder (:1190, :892-914), IntegrityRepair (:901)     *)
(*    integ:   ensure_conversation_integrity_with_reason (:1193): the stamped repair of a   *)
(*             dangling call (:710-714), IntegrityRepair (:700); dedup (:702) see below     *)
(*    the next prompt's push (turn.rs:1308-1311) runs before the turn (compaction :2854,    *)
(*    :3116) and before registration (:3269)                                                *)
(*  fidelity additions after EL's n15 tests (bac24b5a n15_reconcile_tests.rs, read-only):     *)
(*    a replace writes memory's image at the time it was queued (rewrite_history :131-136,  *)
(*      replace_conversation :1425-1441): rwb/rwx snapshot it; while a landed-late          *)
(*      projection is pending that image is before-based and overwrites the after image     *)
(*    integ = the stamped repair of a dangling call (:710-714) at the push; the dedup at    *)
(*      :702 is unreachable from push paths (keep-first: is_late_tool_result :1115-1131,    *)
(*      checked in push_user_message (:1169), push_tool_result (:1103), push_model_output   *)
(*      (:1134), push_unreported_model_output (:1142)), so it is not a trigger. The repair keeps memory's    *)
(*      prefix and still replaces the whole chat file with memory                           *)
(*    failed append: the worker latches pending_write_error (session/persistence.rs:1772-   *)
(*      1776); the next PersistNativeProjectionAndAck runs flush_and_sync first (:2251),    *)
(*      which takes the latch (:1778-1783, :2054) and answers Persistence: reconcile        *)
(*      refuses once, memory unchanged. The item stays memory-only (ma)                     *)
(*    divergent chat file (c32): an outside writer changes the chat file's suffix (cdv)     *)
EXTENDS Reconcile, Sequences

CONSTANTS
  MaxTrans,  \* transient registration refusals (read or re-send queued behind the late write)
  MaxRF,     \* recovery refusals (environment fault; Persistence)
  RWKINDS,   \* rewrite kinds explored, subset of {"compact", "prune", "pop", "integ"}
  AFAIL,     \* TRUE: a prompt's chat append may fail (latched, reported by the next flush)
  DIV,       \* TRUE: an outside writer may change the chat file's suffix once (c32)
  C32,       \* split only: "keep" (refuse, keep pending; add39 case 6) | "rederive" (memory :=
             \* the chat file, as a restart would; new code: NativeRead also returns the items)
  TEST       \* "none", or one of EL's n15 tests: scripted run (see Scr)

VARIABLES
  ckb,    \* disk native checkpoint: history it is a prefix of: "before" | "after" | "cmp"
  mck,    \* memory's view of the disk authority (state.native.checkpoint / authority digest)
  rph,    \* registration phase: "idle" | "read" (reconcile done, read pending)
  regok,  \* the next Selected registration succeeded
  tr,     \* transient refusals spent
  rf,     \* recovery refusals spent
  rwk,    \* kind of the last rewrite, "none" before
  lref,   \* ghost: reason of the last refusal
  rwb,    \* base of the image the queued replace writes
  rwx,    \* items after that base in the image the queued replace writes
  fl,     \* the worker's pending_write_error latch is set
  ma,     \* memory-only items (their append failed)
  cdv,    \* chat file suffix changed by an outside writer: "no" | "yes" | "done"
  st,     \* TEST: script position
  sk      \* TEST: script steps skipped because not enabled

nv2 == <<ckb, mck, rph, regok, tr, rf, rwk, lref>>
nw == <<rwb, rwx, fl, ma, cdv>>
sv == <<st, sk>>
allR2 == <<allR, nv2, nw>>
allS == <<allR2, sv>>

\* RECON values of this module
\*   today, add38, rebase_g        as in Reconcile
\*   fix_real   rebase_g; rewritten memory -> reload_native_history_from_disk as coded:
\*              read (may refuse), checkpoint/lineage installed, memory untouched, pending cleared
\*   fix_plus   fix_real + new code: NativeRead also returns the parsed chat history (already
\*              parsed at jsonl/mod.rs:1931) and reconcile installs it as memory without persisting
\*   split      rebase_g (apex g1-g4) for the append-only case + checkpoint-on-rewrite: every
\*              prefix rewrite (compact, prune, pop) is persisted as one native compound: CAS on
\*              the authority memory knows (mck = disk), a new checkpoint whose boundary is the
\*              rewritten image and after_image = that image (authority rename is the commit
\*              point, recovery materializes the chat file), and memory installs the image only
\*              on Ok; a stale CAS or a failed write changes nothing (memory, chat file and
\*              checkpoint stay; the rewrite is retried at its next boundary). The integrity
\*              repair at the push appends the repaired tail (persist_message) instead of
\*              replacing the chat file (new code in rewrite_history for a tail-only change).
\*              Rebase also accepts a chat file whose suffix is a prefix of memory's (an append
\*              failed, latched and reported) and re-appends memory's missing tail (AdoptRA)
\*   mutants of split: m_split_ckfirst (checkpoint written before the chat replace lands, memory
\*              first, plain replace), m_split_noprune (prune keeps the plain path),
\*              m_split_nocas (no CAS on the authority), m_split_nog3 (rebase without guard 3),
\*              m_split_nora (rebase without the re-append, see AdoptRA)
SPLITLIKE == RECON \in {"split", "m_split_ckfirst", "m_split_noprune", "m_split_nocas", "m_split_nog3", "m_split_nora"}
FIXREAL == RECON = "fix_real"
FIXPLUS == RECON = "fix_plus"
G3 == RECON \in {"rebase_g", "fix_real", "fix_plus", "split", "m_split_ckfirst", "m_split_noprune", "m_split_nocas", "m_split_nora"}
Plain(k) == ~SPLITLIKE \/ (RECON = "m_split_noprune" /\ k = "prune")
AtomicRw == SPLITLIKE /\ RECON # "m_split_ckfirst"

Compat(k, h) == k = h          \* checkpoint boundary is a prefix of that history
ChatOK == Compat(ckb, cbase)
MemOK == Compat(ckb, mbase)
Agree == mbase = cbase /\ nx = cx /\ ma = 0 /\ cdv # "yes"

InitR2 == InitR /\ ckb = "before" /\ mck = "before" /\ rph = "idle" /\ regok = FALSE
          /\ tr = 0 /\ rf = 0 /\ rwk = "none" /\ lref = "none"
          /\ rwb = "none" /\ rwx = 0 /\ fl = FALSE /\ ma = 0 /\ cdv = "no" /\ st = 0 /\ sk = 0

\* ---- wrapped Reconcile/PersistAck actions ----
BaseR2 == BaseR /\ UNCHANGED <<nv2, nw>>
StartR2 == StartR /\ UNCHANGED <<nv2, nw>>
Timeout1R2 == Timeout1R /\ UNCHANGED <<nv2, nw>>
Timeout2R2 == Timeout2R /\ UNCHANGED <<nv2, nw>>
BgNeverR2 == BgNeverR /\ UNCHANGED <<nv2, nw>>
AdoptA2 == AdoptA /\ ckb' = "before" /\ mck' = "before" /\ UNCHANGED <<rph, regok, tr, rf, rwk, lref>>
           /\ UNCHANGED nw
BgLandR2 == BgLandR /\ ckb' = "after" /\ UNCHANGED <<mck, rph, regok, tr, rf, rwk, lref>> /\ UNCHANGED nw
Restart == ma' = 0 /\ fl' = FALSE /\ cdv' = (IF cdv = "yes" THEN "done" ELSE cdv) /\ UNCHANGED <<rwb, rwx>>
CrashR2 == CrashR /\ mck' = ckb /\ rph' = "idle" /\ regok' = FALSE /\ UNCHANGED <<ckb, tr, rf, rwk, lref>>
           /\ Restart
CrashLandR2 == CrashLandR /\ ckb' = "after" /\ mck' = "after" /\ rph' = "idle" /\ regok' = FALSE
               /\ UNCHANGED <<tr, rf, rwk, lref>> /\ Restart
ActorFree == rph = "idle" /\ ~regok /\ (~AtomicRw \/ rwst # "queued")
PushMem2 == PushMem /\ ActorFree /\ UNCHANGED <<nv2, nw>>
AppendPrompt2 == AppendPrompt /\ nx > cx + ma /\ UNCHANGED <<nv2, nw>>
\* the append fails (EACCES/ENOSPC): memory has the item, the chat file does not, latch set
AppendFailR ==
  /\ AFAIL /\ ON /\ XC /\ nx > cx + ma /\ bg # "run" /\ rwst # "queued" /\ ~fl
  /\ ma' = ma + 1 /\ fl' = TRUE
  /\ UNCHANGED allR /\ UNCHANGED nv2 /\ UNCHANGED <<rwb, rwx, cdv>>
\* c32: an outside writer changes the chat file's suffix after the late landing and the prompt
DivergeR ==
  /\ DIV /\ cdv = "no" /\ pend /\ bg = "landed" /\ cbase = "after" /\ nx > 0
  /\ cdv' = "yes"
  /\ UNCHANGED allR /\ UNCHANGED nv2 /\ UNCHANGED <<rwb, rwx, fl, ma>>

\* ---- reconcile outcomes ----
Adopt2(keep, fresh) == AdoptR(keep, fresh) /\ ckb' = (IF fresh THEN "after" ELSE ckb) /\ mck' = "after"
                       /\ rph' = "read" /\ UNCHANGED <<regok, tr, rf, rwk, lref>>
                       /\ ma' = 0 /\ UNCHANGED <<rwb, rwx, fl, cdv>>
\* split rebase: chat file = after ++ a prefix of memory's items; memory := after ++ its items and
\* the missing tail is re-appended (persist_message of memory's last nx - cx items)
AdoptRA ==
  /\ mg' = dg /\ dg' = dg /\ ackg' = dg /\ md' = TRUE /\ pend' = FALSE /\ bg' = "idle"
  /\ mbase' = "after" /\ nx' = nx /\ cx' = nx /\ rev' = (rev \/ mbase = "cmp")
  /\ UNCHANGED <<pc, hist, disc, prep, landed, lands, divs, iters, retries, quiet, last>>
  /\ UNCHANGED <<refs, dretries, nats, ap, code, crashA, cbase, pushed, regfail, plost, crashAt, rwst, rwn>>
  /\ mck' = "after" /\ rph' = "read" /\ UNCHANGED <<ckb, regok, tr, rf, rwk, lref>>
  /\ ma' = 0 /\ UNCHANGED <<rwb, rwx, fl, cdv>>
Clear2 == ClearR /\ rph' = "read" /\ UNCHANGED <<ckb, mck, regok, tr, rf, rwk, lref>> /\ UNCHANGED nw
\* every reconcile re-sends (or flushes) first, so any refusal has consumed the latch
Refuse2(why) == RefuseR /\ lref' = why /\ UNCHANGED <<ckb, mck, rph, regok, tr, rf, rwk>>
                /\ fl' = FALSE /\ UNCHANGED <<rwb, rwx, ma, cdv>>

\* pending cleared, the read checkpoint installed; memory := chat file when setmem
FromDisk(setmem) ==
  /\ pend' = FALSE /\ bg' = "idle"
  /\ mg' = IF bg = "landed" THEN dg ELSE mg
  /\ IF setmem THEN mbase' = cbase /\ nx' = cx /\ ma' = 0 /\ cdv' = (IF cdv = "yes" THEN "done" ELSE cdv)
               ELSE UNCHANGED <<mbase, nx, ma, cdv>>
  /\ mck' = ckb /\ rph' = "read"
  /\ UNCHANGED <<pc, hist, disc, dg, prep, landed, lands, divs, iters, retries, quiet, last, md>>
  /\ UNCHANGED <<refs, dretries, nats>> /\ UNCHANGED <<ap, code, ackg, crashA>>
  /\ UNCHANGED <<cbase, cx, pushed, regfail, plost, crashAt, rwst, rwn, rev>>
  /\ UNCHANGED <<ckb, regok, tr, rf, rwk, lref>> /\ UNCHANGED <<rwb, rwx, fl>>

\* fix_real / fix_plus: reload_native_history_from_disk (actor/mod.rs:1205-1226)
Reload2 ==
  IF ~ChatOK THEN Refuse2("reload_stale")                   \* jsonl:1930-1932 StaleHistory
  ELSE FromDisk(FIXPLUS)

Redrive2 ==
  IF bg = "landed" THEN Adopt2(0, FALSE)                     \* idempotent + marker: Ok
  ELSE IF cx = 0 /\ cbase = "before" /\ ckb = "before" THEN Adopt2(0, TRUE)  \* CAS passes
  ELSE Refuse2("recon_stale")                                \* store.rs:318-325 -> StaleHistory

ReconAct2 ==
  IF RECON = "today" THEN Redrive2
  ELSE IF ~Moved THEN Redrive2                                          \* case 1
  ELSE IF (FIXREAL \/ FIXPLUS) /\ Rewritten THEN Reload2
  ELSE IF bg = "never" THEN Clear2                                      \* case 2
  ELSE IF RECON = "add38" THEN (IF ChatIsAfter /\ cdv # "yes" THEN Adopt2(nx, FALSE) ELSE Refuse2("recon_case4"))
  ELSE IF SPLITLIKE /\ RECON # "m_split_nora" /\ cbase = "after" /\ cx + ma = nx /\ cdv # "yes"
          /\ ~(G3 /\ Rewritten) THEN AdoptRA                             \* rebase + re-append
  ELSE IF ChatIsAfterPlusMem /\ cdv # "yes" /\ ma = 0 /\ ~(G3 /\ Rewritten) THEN Adopt2(nx, FALSE)  \* rebase g1-g4
  ELSE IF SPLITLIKE /\ C32 = "rederive" /\ cdv = "yes" THEN FromDisk(TRUE)
  ELSE Refuse2("recon_case4")

\* ---- registration (actor/mod.rs:1229-1301) ----
RegGate == pc = "failed" /\ ap = "idle" /\ ActorFree /\ rwst # "queued"

ReconcileR2 ==
  /\ RegGate /\ pend /\ bg \in {"landed", "never"} /\ ~Slow /\ nx <= cx + ma
  /\ IF fl THEN Refuse2("flush") ELSE ReconAct2              \* session/persistence.rs:2251-2253

\* nothing pending: reconcile returns Ok at once (:1329-1331)
StartRegR ==
  /\ RegGate /\ ~pend /\ bg # "run" /\ rph' = "read"
  /\ UNCHANGED allR /\ UNCHANGED <<ckb, mck, regok, tr, rf, rwk, lref>> /\ UNCHANGED nw

\* the re-send or the read is queued behind the late write; the actor's 5s timeout fires
\* (:1332-1339, :1258-1264) -> Indeterminate -> refused; pending stays (transient)
RegTimeoutR ==
  /\ RegGate /\ bg = "run" /\ tr < MaxTrans
  /\ tr' = tr + 1 /\ lref' = "timeout"
  /\ UNCHANGED allR /\ UNCHANGED <<ckb, mck, rph, regok, rf, rwk>> /\ UNCHANGED nw

\* recovery refusal inside the re-send (jsonl:2041) or the read (:1918-1923) -> Persistence
RecoverFaultR ==
  /\ rf < MaxRF /\ ((RegGate /\ pend /\ bg = "landed") \/ rph = "read")
  /\ rf' = rf + 1 /\ lref' = "recover" /\ rph' = "idle"
  /\ UNCHANGED allR /\ UNCHANGED <<ckb, mck, regok, tr, rwk>> /\ UNCHANGED nw

\* the read (FIFO: queued appends and replaces have run) and the memory check
ReadR ==
  /\ rph = "read" /\ bg # "run" /\ rwst # "queued" /\ nx <= cx + ma
  /\ IF ChatOK /\ MemOK
       THEN regok' = TRUE /\ rph' = "idle" /\ mck' = ckb
            /\ UNCHANGED allR /\ UNCHANGED <<ckb, tr, rf, rwk, lref>>
       ELSE /\ regfail < MaxReg /\ regfail' = regfail + 1 /\ rph' = "idle"
            /\ lref' = IF ChatOK THEN "read_mem" ELSE "read_chat"
            /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, nx, cx, pushed, plost, crashAt, rwst, rwn, rev>>
            /\ UNCHANGED <<ckb, mck, regok, tr, rf, rwk>>
  /\ UNCHANGED nw

\* ---- rewrites (any kind) before registration, with or without a pending projection ----
RewriteMem2(k) ==
  /\ ON /\ rwn < MaxRW /\ rwst = "none" /\ pc = "failed" /\ ap = "idle" /\ ActorFree /\ nx <= cx + ma
  /\ rwn' = rwn + 1 /\ rwk' = k
  /\ IF k = "integ" /\ SPLITLIKE
       THEN /\ rwst' = "ok"                                          \* tail appended, no replace
            /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, rwb, rwx, ma>>
       ELSE /\ rwst' = "queued"
            /\ IF k = "integ"
                 THEN rwb' = mbase /\ rwx' = nx /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, ma>>
               ELSE IF AtomicRw /\ ~Plain(k)
                 THEN rwb' = "cmp" /\ rwx' = 0 /\ UNCHANGED <<mbase, nx, pushed, ckb, mck, ma>>  \* persist, then install
               ELSE /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0 /\ ma' = 0 /\ rwb' = "cmp" /\ rwx' = 0  \* memory first (prod)
                    /\ IF RECON = "m_split_ckfirst" THEN ckb' = "cmp" /\ mck' = "cmp" ELSE UNCHANGED <<ckb, mck>>
  /\ UNCHANGED allv /\ UNCHANGED <<cbase, cx, regfail, plost, crashAt, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, lref>> /\ UNCHANGED <<fl, cdv>>

Overwrite == cdv' = (IF cdv = "yes" THEN "done" ELSE cdv)
RewriteOkR2 ==
  /\ rwst = "queued" /\ bg # "run"
  /\ IF AtomicRw /\ ~Plain(rwk)
       THEN IF ckb = mck \/ RECON = "m_split_nocas"
              THEN /\ rwst' = "ok" /\ ckb' = "cmp" /\ mck' = "cmp" /\ cbase' = "cmp" /\ cx' = 0
                   /\ mbase' = "cmp" /\ nx' = 0 /\ pushed' = 0 /\ ma' = 0 /\ Overwrite
              ELSE /\ rwst' = "failed" /\ UNCHANGED <<ckb, mck, cbase, cx, mbase, nx, pushed, ma, cdv>>  \* CAS stale
       ELSE /\ rwst' = "ok" /\ cbase' = rwb /\ cx' = rwx /\ ma' = 0 /\ Overwrite
            /\ UNCHANGED <<ckb, mck, mbase, nx, pushed>>
  /\ UNCHANGED allv /\ UNCHANGED <<regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED <<rph, regok, tr, rf, rwk, lref>> /\ UNCHANGED <<rwb, rwx, fl>>

\* the replace (or the split compound) fails: warn only, nothing on disk changes, memory as is
RewriteFailR2 ==
  /\ RWFAIL /\ rwst = "queued" /\ bg # "run"
  /\ rwst' = "failed"
  /\ UNCHANGED allv /\ UNCHANGED <<mbase, cbase, nx, cx, pushed, regfail, plost, crashAt, rwn, rev>>
  /\ UNCHANGED nv2 /\ UNCHANGED nw

\* ---- EL's n15 tests as scripts (TEST # "none") ----
\* setup = n15_refused_fixture: the Selected turn refused with the projection write in flight
\* (pending, memory = before, chat file = before); then the test's steps in order. A step
\* that is not enabled is skipped (sk counts them), e.g. a Read after a refused reconcile.
\* "Reg" = the reconcile that starts a registration; "EndReg" ends it without the read (the
\* test calls reconcile_native_history_projection directly)
EndRegR == TEST # "none" /\ rph = "read" /\ rph' = "idle" /\ UNCHANGED allR
           /\ UNCHANGED <<ckb, mck, regok, tr, rf, rwk, lref>> /\ UNCHANGED nw
Scr ==
  CASE TEST = "trace_a"   -> <<"BgLand", "Push", "Append", "Reg", "Read">>
    [] TEST = "trace_b"   -> <<"BgNever", "Push", "Append", "Reg", "Read">>
    [] TEST = "c30"       -> <<"BgNever", "Push", "Append", "Reg", "Read">>
    [] TEST = "c31"       -> <<"BgLand", "Reg">>
    [] TEST = "c32"       -> <<"BgLand", "Push", "Append", "Diverge", "Reg", "Read">>
    [] TEST = "c33"       -> <<"BgLand", "Push", "Append", "Reg", "Read">>
    [] TEST = "c34"       -> <<"BgLand", "Push", "Append", "Reg">>
    [] TEST = "c36"       -> <<"BgNever", "Push", "Append", "Reg">>
    [] TEST = "rw_failed" -> <<"BgLand", "Push", "Append", "Rw:compact", "RwFail", "Reg">>
    [] TEST = "c38"       -> <<"BgLand", "Push", "Append", "Rw:compact", "RwOk", "Reg", "Read", "Reg", "Read">>
    [] TEST = "c37"       -> <<"BgLand", "Push", "Append", "Rw:prune", "RwOk", "Reg", "Read">>
    [] TEST = "flush"     -> <<"BgLand", "Rw:compact", "RwFail", "Push", "AppendFail", "Reg">>
    [] TEST = "adopt_cmp" -> <<"BgNever", "Reg", "EndReg", "Rw:compact", "RwOk", "Reg", "Read">>
    [] TEST = "pop"       -> <<"BgLand", "Rw:pop", "RwOk", "Push", "Append", "Reg", "Read">>
    [] TEST = "repair"    -> <<"BgLand", "Push", "Append", "Rw:integ", "RwOk", "Push", "Append", "Reg", "Read">>
    [] OTHER              -> << >>
\* each test's assertions on the final state
Expect ==
  CASE TEST \in {"trace_a", "c33"} -> regok /\ ~pend /\ mbase = "after" /\ nx = 1 /\ Agree
    [] TEST \in {"trace_b", "c30"} -> regok /\ ~pend /\ mbase = "before" /\ nx = 1 /\ Agree
    [] TEST = "c31"       -> ~pend /\ mbase = "after" /\ nx = 0 /\ Agree /\ regfail = 0
    [] TEST = "c32"       -> pend /\ regfail = 1 /\ mbase = "before" /\ nx = 1 /\ cdv = "yes"
    [] TEST = "c34"       -> ~pend /\ mbase = "after" /\ nx = 1 /\ Agree /\ regfail = 0
    [] TEST = "c36"       -> ~pend /\ mbase = "before" /\ nx = 1 /\ Agree /\ regfail = 0
    [] TEST = "rw_failed" -> ~pend /\ Agree /\ regfail = 0
    [] TEST = "c38"       -> regok /\ regfail = 0 /\ ~pend /\ Agree /\ mbase = "cmp"
    [] TEST = "c37"       -> regok /\ regfail = 0 /\ ~pend /\ Agree /\ mbase = "cmp"
    [] TEST = "flush"     -> regfail = 1 /\ nx = 1
    [] TEST = "adopt_cmp" -> regok /\ regfail = 0
    [] TEST = "pop"       -> regok /\ regfail = 0 /\ ~pend /\ Agree /\ mbase = "cmp" /\ nx = 1
    [] TEST = "repair"    -> regok /\ regfail = 0 /\ ~pend /\ Agree /\ mbase = "after" /\ nx = 2
    [] OTHER              -> TRUE
\* what the surviving design should assert instead (the ruling; see the HANDOFF)
ExpectSplit ==
  CASE TEST \in {"c38", "c37"} -> regok /\ regfail = 0 /\ ~pend /\ Agree      \* rewrite deferred
    [] TEST = "pop"       -> regok /\ regfail = 0 /\ ~pend /\ Agree /\ nx = 1
    [] TEST = "c32"       -> regok /\ ~pend /\ Agree                           \* C32 = "rederive"
    [] OTHER              -> Expect

Act(l) ==
  CASE l = "BgLand" -> BgLandR2 [] l = "BgNever" -> BgNeverR2 [] l = "Push" -> PushMem2
    [] l = "Append" -> AppendPrompt2 [] l = "AppendFail" -> AppendFailR [] l = "Diverge" -> DivergeR
    [] l = "Reg" -> (ReconcileR2 \/ StartRegR) [] l = "Read" -> ReadR [] l = "EndReg" -> EndRegR
    [] l = "RwOk" -> RewriteOkR2 [] l = "RwFail" -> RewriteFailR2
    [] l = "Rw:compact" -> RewriteMem2("compact") [] l = "Rw:prune" -> RewriteMem2("prune")
    [] l = "Rw:pop" -> RewriteMem2("pop") [] l = "Rw:integ" -> RewriteMem2("integ")
    [] OTHER -> FALSE
SetupL == {"Base", "Start", "Timeout1", "Timeout2"}
Step(l, A) ==
  /\ A
  /\ IF TEST = "none" THEN UNCHANGED sv
     ELSE IF pc # "failed" THEN l \in SetupL /\ UNCHANGED sv
     ELSE /\ st < Len(Scr) /\ Scr[st + 1] = l
          /\ (st > 0 \/ (pend /\ bg = "run" /\ nx = 0))
          /\ st' = st + 1 /\ sk' = sk
SkipR ==
  /\ TEST # "none" /\ pc = "failed" /\ st > 0 /\ st < Len(Scr) /\ ~ENABLED Act(Scr[st + 1])
  /\ st' = st + 1 /\ sk' = sk + 1 /\ UNCHANGED allR2
Done == TEST # "none" /\ st = Len(Scr)
TestExpect == Done => Expect
TestExpectSplit == Done => ExpectSplit
W_TestDone == ~Done

NextR2 ==
  \/ Step("Base", BaseR2) \/ Step("Start", StartR2) \/ Step("Timeout1", Timeout1R2)
  \/ Step("Timeout2", Timeout2R2) \/ Step("BgNever", BgNeverR2)
  \/ Step("AdoptA", AdoptA2) \/ Step("BgLand", BgLandR2) \/ Step("Crash", CrashR2)
  \/ Step("CrashLand", CrashLandR2) \/ Step("Push", PushMem2) \/ Step("Append", AppendPrompt2)
  \/ Step("AppendFail", AppendFailR) \/ Step("Diverge", DivergeR)
  \/ Step("Reg", ReconcileR2) \/ Step("Reg", StartRegR) \/ Step("Timeout", RegTimeoutR)
  \/ Step("Recover", RecoverFaultR) \/ Step("Read", ReadR) \/ Step("EndReg", EndRegR)
  \/ \E k \in RWKINDS : Step("Rw:" \o k, RewriteMem2(k))
  \/ Step("RwOk", RewriteOkR2) \/ Step("RwFail", RewriteFailR2)
  \/ SkipR

\* fairness: the system's own steps only; environment faults (crash, failed append, outside
\* write, recovery refusal, transient timeout) may happen but are never forced, so a fault
\* cannot be what ends a wedge
NextFair ==
  \/ Step("Base", BaseR2) \/ Step("Start", StartR2) \/ Step("Timeout1", Timeout1R2)
  \/ Step("Timeout2", Timeout2R2) \/ Step("BgNever", BgNeverR2)
  \/ Step("AdoptA", AdoptA2) \/ Step("BgLand", BgLandR2)
  \/ Step("Push", PushMem2) \/ Step("Append", AppendPrompt2)
  \/ Step("Reg", ReconcileR2) \/ Step("Reg", StartRegR) \/ Step("Read", ReadR)
  \/ Step("EndReg", EndRegR)
  \/ \E k \in RWKINDS : Step("Rw:" \o k, RewriteMem2(k))
  \/ Step("RwOk", RewriteOkR2) \/ Step("RwFail", RewriteFailR2)
  \/ SkipR

SpecR2 == InitR2 /\ [][NextR2]_allS /\ WF_allS(NextFair)

\* ---- invariants and properties ----
\* MemChatAgree without the states where a rewrite's replace failed (prod's warn-only path,
\* persistence.rs:2236-2243, leaves memory and chat apart whatever reconcile does)
MemChatAgreeR == rwst # "failed" => MemChatAgree
\* MemChatAgree outside an in-flight replace (rwst = "queued": memory is ahead of the chat
\* file until the fire-and-forget ReplaceChatHistory runs, persistence.rs:2231-2243); covers a
\* never-landed late write (bg = "never"), a failed replace (rwst = "failed"), a failed append
\* (ma > 0) and an outside write (cdv)
MemChatAgreeQ == rwst # "queued" => (MemChatAgree /\ ((~pend /\ bg # "run") => (ma = 0 /\ cdv # "yes")))
\* the same without the failed replace
MemChatAgreeQR == rwst \notin {"queued", "failed"} => MemChatAgreeQ
\* registration installs the disk checkpoint; it must agree with chat and memory after success
RegSound == regok => (ChatOK /\ MemOK)
\* at the step of any restart: nothing pending, memory = chat file
PostCrashAgreeA == [][(crashA' > crashA) => (~pend' /\ mbase' = cbase' /\ nx' = pushed' /\ nx' >= cx')]_allR2
\* liveness: a failed turn's next Selected registration eventually succeeds
RegistrationLive == (pc = "failed") ~> regok
\* ---- witnesses (expected VIOLATED) ----
W_RegOk == ~regok
W_RegOkAfterRw == ~(regok /\ rwst = "ok")
W_RwPend(k) == ~(rwk = k /\ rwst # "none" /\ pend /\ ~regok)
W_RwCompact == W_RwPend("compact")
W_RwPrune == W_RwPend("prune")
W_RwPop == W_RwPend("pop")
W_RwInteg == W_RwPend("integ")
W_RefReadChat == lref # "read_chat"
W_RefReadMem == lref # "read_mem"
W_RefReload == lref # "reload_stale"
W_RefTimeout == lref # "timeout"
W_RefRecover == lref # "recover"
W_RefFlush == lref # "flush"
W_NoPendRwWedge == ~(~pend /\ regfail = MaxReg /\ rwst = "ok" /\ crashA = 0 /\ ~regok)
W_CasStale == ~(rwst = "failed" /\ pend /\ bg = "landed" /\ mbase # "cmp")
W_RwFailed == ~(rwst = "failed" /\ ~pend)
W_CompLandedReg == ~(rwst = "ok" /\ bg \in {"landed", "idle"} /\ dg > 1 /\ ckb = "cmp" /\ regok)
W_Diverged == cdv # "yes"
W_MemOnly == ma = 0
=============================================================================
