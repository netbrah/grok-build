---------------------------- MODULE AbandonedCancel ----------------------------
(***************************************************************************)
(* kp-port-b cancel: the abandoned-group refusal predicate (FOR-8 r3 A).   *)
(* code @b467d449, ST = crates/codegen/xai-grok-sampling-types/src,       *)
(* CS = crates/codegen/xai-chat-state/src:                                 *)
(*  native_pending_context ST/conversation/native_search_history.rs:480-  *)
(*   537: tail = items after the last Assistant/BackendToolCall/Reasoning/ *)
(*   Discovery; any ToolResult => Results{[user, parts]} (:497-517); parts *)
(*   carry type/tool_use_id/content only (:502-508); live_binding only for *)
(*   Results (:523-535).                                                   *)
(*  native_pending_action :859-975: abandoned = AbandonedPending or a      *)
(*   terminal marker (:870-876) => OmitSendOnly iff Fresh /\ terminal,     *)
(*   else Err(Incomplete) (:877-883). live: Fresh => Err (:884-886);       *)
(*   Waiting clients => exactly one tool_result per Waiting id and nothing *)
(*   else => ContinueOriginal (:900-931); no Waiting + non-empty Results   *)
(*   => Err (:967-973).                                                    *)
(*  synthetic cancel: repair_dangling_tool_calls_with ST/conversation.rs:  *)
(*   3230-3301 (is_error by text prefix :3279-3286, text :3352-3361);      *)
(*   ToolResultItem has no provenance (:531-545). dedup keeps the LAST     *)
(*   result per id (:3363-3366).                                           *)
(*  Rejected arm CS/persistence.rs:3090-3126 (Waiting->Unavailable :3091-  *)
(*   3097, LivePending->AbandonedPending, exchanges Terminal, marker       *)
(*   or_insert {Cancelled, Some(occ), observed_bytes, None} :3116-3125).   *)
(*  reload: ChatState::new repairs dangling calls in memory before the     *)
(*   actor exists (CS/actor/state.rs:222-237); checkpoint installed at     *)
(*   CS/actor/mod.rs:1073-1076.                                            *)
(* OPTION: "base" (code), "opt1" (abandoned arm also accepts a Results     *)
(*  tail of only synthetic cancellations, text-matched), "opt2" (classifier*)
(*  turns such a tail into Fresh for every consumer), "opt3" (apex add30   *)
(*  A(a): abandoned /\ terminal /\ Results /\ every tool_result id is an   *)
(*  Unavailable waiting client of the same response; text parts allowed). *)
(* FLIP: apex add30 A(b) cancel transition (Rejected-arm effects) runs at  *)
(*  the repair. ORDER: which write lands first, "h" (repaired history) or  *)
(*  "k" (checkpoint), then "u" (the user prompt). LOADPASS: the load-time  *)
(*  pass after reload: "none", "repaired" (ids ChatState::new synthesized, *)
(*  apex), "answered" (every Waiting id answered in the loaded history).   *)
(***************************************************************************)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS OPTION, FLIP, ORDER, LOADPASS, CRASH, ECHO, LATE, NOTEXT, MaxSends,
          INACT, SWITCHW, KFAIL, BR, STAMP, MUT, MAXCRASH, LATEPOST,
          LOADSTAMP, LFAIL, FULLW, COMPACTDROP
\* (F', PR #25 @0afcd5ce) LOADSTAMP: who stamps results ChatState::new synthesizes at load:
\*  "any" (design rows) or "switch" (CS/actor/state.rs:233-234: only the switch). LFAIL: the
\*  load pass's own checkpoint write may fail (D at registration: write_native_cancel returns
\*  true, load_repaired is cleared, mutations.rs:796-801, settle sets unavailable). FULLW: a
\*  later full-history write (IntegrityRepair/RetainedPrune/compaction) persists the in-memory
\*  history with its stamps (compaction stubs keep `repair`, compaction_utils.rs:589,:684).
\*  COMPACTDROP: mutant, that write loses the stamps.
\* (F, apex add31 @97a1c20) BR: which write_native_cancel branch a writing cancel takes
\*  (CS/actor/mutations.rs:729-776 @35ee7192): "ok"; "U" native.unavailable (:737, no k,
\*  no flip, sends refuse); "N" no in-memory checkpoint (:741-743, no k, no flip, sends
\*  carry no native group = "plain"; disk may still hold the pre-cancel checkpoint);
\*  "B" cancel_clients Err (:748-751, no k, unavailable; deterministic, so the load pass
\*  may hit it again); "D" the queued k fails on disk (settled :794-805).
\*  STAMP: provenance stamp on synthesized results, written inside h: "off", "gated"
\*  (stamp iff selected \/ switch, add31 (i)), "always" (add31 (ii)).
\*  LOADPASS "marked": load pass ids = repaired-now \cup stamped-in-loaded-history.
\*  MUT (mutants): "keepstamp" (a late real result keeps the stamp), "textstamp"
\*  (stamped ids derived from the cancel text prefix, so echoed real results count).
\*  MAXCRASH: crash/reload budget. LATEPOST: a late real result may land after a
\*  reload (TRUE in pre-F cfgs; FALSE in F: the tool run died with the process).
\* (E, PR #25 @35ee7192) INACT: the cancelled turn's bound build may be Inactive (the
\*  next send is Selected: per-turn mode flip). SWITCHW: NATIVE_CANCEL_TRANSITION_WRITES_
\*  IN_INACTIVE (persistence.rs:154, default FALSE); with FALSE an Inactive cancel neither
\*  writes nor flips memory (write_native_cancel returns first, mutations.rs:735-739).
\*  KFAIL: the queued checkpoint write may fail (memory already flipped, mutations.rs:
\*  770-775; the history repair still lands next on the channel).

Clients == {"c1", "c2"}
Kinds   == {"wait", "real", "synth"}

VARIABLES cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw,
          didCancel, act, sent, omitted, sends, resumed, gap, unav,
          stp, dstp, nock, nc, lpReal, lpm, lpAll

vars == <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw,
          didCancel, act, sent, omitted, sends, resumed, gap, unav,
          stp, dstp, nock, nc, lpReal, lpm, lpAll>>

Ckpt == [g : {"live", "abandoned"}, t : {"none", "cancelled"}, w : SUBSET Clients]

TypeOK ==
  /\ cl \in [Clients -> Kinds] /\ dconv \in [Clients -> Kinds]
  /\ echo \in [Clients -> BOOLEAN] /\ grp \in {"live", "abandoned"}
  /\ term \in {"none", "cancelled"} /\ waitingC \subseteq Clients /\ dur \in Ckpt
  /\ txt \in BOOLEAN /\ dtxt \in BOOLEAN
  /\ phase \in {"turn", "cancelled", "reloaded", "sent"}
  /\ act \in {"none", "cont", "omit", "err", "unav", "plain"} /\ unav \in BOOLEAN
  /\ stp \subseteq Clients /\ dstp \subseteq Clients /\ nock \in BOOLEAN /\ lpReal \in BOOLEAN /\ lpm \in BOOLEAN /\ lpAll \in BOOLEAN
  /\ sent \in [Clients -> {"none", "real", "synth"}]

Init ==
  /\ cl = [c \in Clients |-> "wait"] /\ dconv = cl /\ echo = [c \in Clients |-> FALSE]
  /\ grp = "live" /\ term = "none" /\ waitingC = Clients
  /\ dur = [g |-> "live", t |-> "none", w |-> Clients]
  /\ txt = FALSE /\ dtxt = FALSE /\ phase = "turn" /\ pw = << >>
  /\ didCancel = FALSE /\ act = "none" /\ sent = [c \in Clients |-> "none"]
  /\ omitted = FALSE /\ sends = 0 /\ resumed = FALSE /\ gap = FALSE /\ unav = FALSE
  /\ stp = {} /\ dstp = {} /\ nock = FALSE /\ nc = 0 /\ lpReal = FALSE /\ lpm = FALSE /\ lpAll = FALSE

EchoSet == IF ECHO THEN BOOLEAN ELSE {FALSE}

\* a real completion before any cancel (persist_and_push: memory and store)
Complete(c) ==
  /\ phase = "turn" /\ cl[c] = "wait"
  /\ \E e \in EchoSet : echo' = [echo EXCEPT ![c] = e]
  /\ cl' = [cl EXCEPT ![c] = "real"] /\ dconv' = [dconv EXCEPT ![c] = "real"]
  /\ UNCHANGED <<grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll>>

\* user cancel then the next prompt: repair synthesizes every dangling result;
\* FLIP applies the Rejected-arm effects in memory; writes are queued.
Cancel ==
  /\ phase = "turn" /\ \E c \in Clients : cl[c] = "wait"
  /\ cl' = [c \in Clients |-> IF cl[c] = "wait" THEN "synth" ELSE cl[c]]
  /\ txt' \in (IF NOTEXT THEN BOOLEAN ELSE {TRUE})
  /\ didCancel' = TRUE /\ phase' = "cancelled"
  /\ \E sel \in (IF INACT THEN BOOLEAN ELSE {TRUE}) :
     LET wr   == FLIP /\ (sel \/ SWITCHW)
         flip == wr /\ BR \in {"ok", "D"}
         stamping == STAMP = "always" \/ (STAMP = "gated" /\ (sel \/ SWITCHW)) IN
     /\ IF flip
          THEN /\ grp' = "abandoned" /\ term' = "cancelled" /\ waitingC' = {}
               /\ pw' = IF ORDER = "h" THEN <<"h", "k", "u">> ELSE <<"k", "h", "u">>
          ELSE /\ UNCHANGED <<grp, term, waitingC>> /\ pw' = <<"h", "u">>
     /\ unav' = (unav \/ (wr /\ BR \in {"U", "B"}))
     /\ nock' = (nock \/ (wr /\ BR = "N"))
     /\ stp' = IF stamping THEN stp \cup {c \in Clients : cl[c] = "wait"} ELSE stp
  /\ UNCHANGED <<echo, dconv, dur, dtxt, act, sent, omitted, sends, resumed, gap,
                 dstp, nc, lpReal, lpm, lpAll>>

Write ==
  /\ pw # << >>
  \* KFAIL: the checkpoint write fails; memory stays flipped but settle_native_cancel_ack
  \* sets native.unavailable (in-memory only), so Selected sends in this process refuse
  \* (ReadNativeHistory -> Err, actor/mod.rs:532-533) until restart.
  /\ CASE Head(pw) = "h" -> dconv' = cl /\ dstp' = stp /\ UNCHANGED <<dur, dtxt, unav>>
       [] Head(pw) = "k" -> /\ \E ok \in (IF KFAIL THEN BOOLEAN ELSE IF BR = "D" THEN {FALSE} ELSE {TRUE}) :
                                 /\ dur' = IF ok THEN [g |-> grp, t |-> term, w |-> waitingC] ELSE dur
                                 /\ unav' = (unav \/ ~ok)
                            /\ UNCHANGED <<dconv, dtxt, dstp>>
       [] Head(pw) = "u" -> dtxt' = txt /\ UNCHANGED <<dconv, dur, unav, dstp>>
  /\ pw' = Tail(pw)
  /\ UNCHANGED <<cl, echo, grp, term, waitingC, txt, phase, didCancel, act, sent,
                 omitted, sends, resumed, gap, stp, nock, nc, lpReal, lpm, lpAll>>

\* a cancel racing a real completion: the real result lands after the
\* synthetic one; dedup keeps the last (real), in memory and store.
Late(c) ==
  /\ LATE /\ pw = << >> /\ phase \in {"cancelled", "sent", "reloaded"} /\ cl[c] = "synth"
  /\ IF LATEPOST THEN TRUE ELSE nc = 0
  /\ cl' = [cl EXCEPT ![c] = "real"] /\ dconv' = [dconv EXCEPT ![c] = "real"]
  /\ \E e \in EchoSet : echo' = [echo EXCEPT ![c] = e]
  \* dedup keeps the late real item, which carries no stamp (ST/conversation.rs:3363-3366)
  /\ stp' = IF MUT = "keepstamp" THEN stp ELSE stp \ {c}
  /\ dstp' = IF MUT = "keepstamp" THEN dstp ELSE dstp \ {c}
  /\ UNCHANGED <<grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, nock, nc, lpReal, lpm, lpAll>>

\* process death at any point, then reload from the store
Crash ==
  /\ CRASH /\ nc < MAXCRASH
  /\ LET rep    == {c \in Clients : dconv[c] = "wait"}
         marked == {c \in dstp : MUT = "keepstamp" \/ dconv[c] = "synth"}
                   \cup (IF MUT = "textstamp" THEN {c \in Clients : dconv[c] = "real" /\ echo[c]} ELSE {})
         ids  == CASE LOADPASS = "none"     -> {}
                   [] LOADPASS = "repaired" -> rep
                   [] LOADPASS = "answered" -> {c \in dur.w : TRUE}
                   [] LOADPASS = "marked"   -> rep \cup marked
         \* cancel_clients acts only on ids still Waiting under a LivePending group (cancel_target)
         can  == FLIP /\ dur.g = "live" /\ (ids \cap dur.w) # {} IN
     \E okl \in (IF can /\ (BR \in {"B", "D"} \/ LFAIL) THEN BOOLEAN ELSE {TRUE}) :
     LET fire == can /\ okl
         ck   == IF fire THEN [g |-> "abandoned", t |-> "cancelled", w |-> {}] ELSE dur IN
     /\ cl' = [c \in Clients |-> IF dconv[c] = "wait" THEN "synth" ELSE dconv[c]]
     /\ grp' = ck.g /\ term' = ck.t /\ waitingC' = ck.w /\ dur' = ck
     /\ didCancel' = (didCancel \/ rep # {})
     /\ gap' = (dur.g = "live" /\ \E c \in Clients : dconv[c] = "synth")
     /\ unav' = (can /\ ~okl)
     /\ lpReal' = (lpReal \/ (fire /\ \E c \in ids \cap dur.w : dconv[c] = "real"))
     /\ lpm' = (lpm \/ (fire /\ (rep \cap dur.w) = {}))
     /\ lpAll' = (lpAll \/ (fire /\ \A c \in Clients : dconv[c] = "real"))
     /\ stp' = IF STAMP = "off" THEN {}
               ELSE dstp \cup (IF LOADSTAMP = "any" \/ SWITCHW THEN rep ELSE {})
  /\ txt' \in (IF NOTEXT THEN {dtxt, TRUE} ELSE {TRUE})
  /\ phase' = "reloaded" /\ pw' = << >> /\ resumed' = TRUE /\ act' = "none"
  /\ nock' = FALSE /\ nc' = nc + 1
  /\ UNCHANGED <<echo, dconv, dtxt, sent, omitted, sends, dstp>>

Answered == {c \in Clients : cl[c] # "wait"}
LooksSynth(c) == cl[c] = "synth" \/ (cl[c] = "real" /\ echo[c])   \* text match only
SynthOnly == Answered # {} /\ \A c \in Answered : LooksSynth(c)

NextIn == IF Answered = {} THEN (IF txt THEN "fresh" ELSE "none")
          ELSE IF OPTION = "opt2" /\ SynthOnly THEN "fresh" ELSE "results"

Abandoned == grp = "abandoned" \/ term # "none"
Terminal  == term # "none"

Decide ==
  IF Abandoned
    THEN IF Terminal /\ \/ NextIn = "fresh"
                        \/ (OPTION = "opt1" /\ NextIn = "results" /\ SynthOnly)
                        \/ (OPTION = "opt3" /\ NextIn = "results" /\ \A c \in Answered : c \notin waitingC)
           THEN "omit" ELSE "err"
  ELSE IF NextIn = "fresh" THEN "err"
  ELSE IF waitingC # {}
         THEN IF NextIn = "results" /\ ~txt /\ Answered = waitingC THEN "cont" ELSE "err"
  ELSE IF NextIn = "results" THEN "err" ELSE "cont"

Send ==
  /\ sends < MaxSends /\ pw = << >>
  /\ \/ phase \in {"cancelled", "reloaded"}
     \/ phase = "turn" /\ Answered = Clients     \* normal continuation, no cancel
  /\ act' = IF unav THEN "unav" ELSE IF nock THEN "plain" ELSE Decide
  /\ sent' = IF ~unav /\ ~nock /\ Decide \in {"cont", "omit"}
               THEN [c \in Clients |-> IF cl[c] = "wait" THEN "none" ELSE cl[c]]
               ELSE [c \in Clients |-> "none"]
  /\ omitted' = (omitted \/ (~unav /\ ~nock /\ Decide = "omit"))
  /\ phase' = "sent" /\ sends' = sends + 1
  /\ UNCHANGED <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, pw, didCancel,
                 resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll>>

\* a later full-history write of the in-memory conversation (stamps ride along)
FullWrite ==
  /\ FULLW /\ pw = << >> /\ phase # "turn"
  /\ LET nd == IF COMPACTDROP THEN {} ELSE stp IN
     /\ (dconv # cl \/ dstp # nd)
     /\ dconv' = cl /\ dstp' = nd
  /\ UNCHANGED <<cl, echo, grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, nock, nc, lpReal, lpm, lpAll>>

Next == \/ \E c \in Clients : Complete(c) \/ Late(c)
        \/ Cancel \/ Write \/ Send \/ Crash \/ FullWrite

Spec == Init /\ [][Next]_vars

\* ---- invariants ---------------------------------------------------------
\* replay: a synthetic cancellation is never ContinueOriginal'd into the live original
NoSynthReplay      == ~(act = "cont" /\ \E c \in Clients : sent[c] = "synth")
\* replay: once omitted as abandoned, the group never continues
NoContAfterOmit    == ~(omitted /\ act = "cont")
\* drop: a real result is never sent under an abandon unless a cancel happened
NoRealAbandoned    == ~(act = "omit" /\ ~didCancel)
\* drop: a send never goes out with a real result missing from the payload
NoRealDropped      == act \in {"cont", "omit"} =>
                        \A c \in Clients : sent[c] = "none" => cl[c] = "wait"
\* residue: what was sent as synthetic is still synthetic (dedup keeps last)
NoRewriteAfterSend == \A c \in Clients : sent[c] = "synth" => cl[c] = "synth"
\* liveness as safety: the in-process send after a pure synthetic cancel is not refused (red test)
CancelNotStuck     == ~(act = "err" /\ didCancel /\ ~resumed /\ \A c \in Clients : cl[c] = "synth")
\* ... nor after a mixed (partly real) cancel
MixedNotStuck      == ~(act = "err" /\ didCancel /\ ~resumed)
\* ... nor after a crash and reload
ReloadNotStuck     == ~(act = "err" /\ didCancel /\ resumed)
\* a normal continuation (no cancel, every result real) is never refused
NormalNotRefused   == ~(act = "err" /\ ~didCancel /\ ~resumed)
\* accounting: a Cancelled marker comes with the Rejected-arm effects, in memory and on disk
MarkerConsistent   == /\ (term = "cancelled" => grp = "abandoned" /\ waitingC = {})
                      /\ (dur.t = "cancelled" => dur.g = "abandoned" /\ dur.w = {})
\* ---- witnesses (expected VIOLATED) ----------------------------------------
W_NoOmit     == act # "omit"
W_NoCont     == act # "cont"
W_NoMixed    == ~(didCancel /\ \E c \in Clients : cl[c] = "real" /\ act = "omit")
W_NoLate     == ~(sent # [c \in Clients |-> "none"] /\ \E c \in Clients : sent[c] = "synth" /\ cl[c] = "real")
W_NoReloadSend == ~(resumed /\ act # "none")
W_NoGap      == ~gap
W_NoUnav     == act # "unav"   \* E: in-process fail-closed after a failed cancel write
\* ---- F (add31) --------------------------------------------------------------
\* the load pass never abandons a group through an id whose stored result is real
NoRealAbandonedLP == ~lpReal
\* outcome level: the load pass never abandons a group whose stored results are all real
NoAllRealAbandonLP == ~lpAll
\* reload-stuck while a synthetic result is still in history (the cancel is still visible)
ReloadNotStuckS == ~(act = "err" /\ didCancel /\ resumed /\ \E c \in Clients : cl[c] = "synth")
\* synthetic replay after a reload (the R1/R2 half a load pass can close)
NoSynthReplayR == ~(act = "cont" /\ resumed /\ \E c \in Clients : sent[c] = "synth")
W_NoPlain    == act # "plain"
W_NoMarkedFire == ~lpm   \* the load pass fired on stamps alone
W_NoSecondCrash == nc < 2
=============================================================================
