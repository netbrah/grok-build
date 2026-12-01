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
          INACT, SWITCHW, KFAIL
\* (E, PR #25 @35ee7192) INACT: the cancelled turn's bound build may be Inactive (the
\*  next send is Selected: per-turn mode flip). SWITCHW: NATIVE_CANCEL_TRANSITION_WRITES_
\*  IN_INACTIVE (persistence.rs:154, default FALSE); with FALSE an Inactive cancel neither
\*  writes nor flips memory (write_native_cancel returns first, mutations.rs:735-739).
\*  KFAIL: the queued checkpoint write may fail (memory already flipped, mutations.rs:
\*  770-775; the history repair still lands next on the channel).

Clients == {"c1", "c2"}
Kinds   == {"wait", "real", "synth"}

VARIABLES cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw,
          didCancel, act, sent, omitted, sends, resumed, gap, unav

vars == <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw,
          didCancel, act, sent, omitted, sends, resumed, gap, unav>>

Ckpt == [g : {"live", "abandoned"}, t : {"none", "cancelled"}, w : SUBSET Clients]

TypeOK ==
  /\ cl \in [Clients -> Kinds] /\ dconv \in [Clients -> Kinds]
  /\ echo \in [Clients -> BOOLEAN] /\ grp \in {"live", "abandoned"}
  /\ term \in {"none", "cancelled"} /\ waitingC \subseteq Clients /\ dur \in Ckpt
  /\ txt \in BOOLEAN /\ dtxt \in BOOLEAN
  /\ phase \in {"turn", "cancelled", "reloaded", "sent"}
  /\ act \in {"none", "cont", "omit", "err", "unav"} /\ unav \in BOOLEAN
  /\ sent \in [Clients -> {"none", "real", "synth"}]

Init ==
  /\ cl = [c \in Clients |-> "wait"] /\ dconv = cl /\ echo = [c \in Clients |-> FALSE]
  /\ grp = "live" /\ term = "none" /\ waitingC = Clients
  /\ dur = [g |-> "live", t |-> "none", w |-> Clients]
  /\ txt = FALSE /\ dtxt = FALSE /\ phase = "turn" /\ pw = << >>
  /\ didCancel = FALSE /\ act = "none" /\ sent = [c \in Clients |-> "none"]
  /\ omitted = FALSE /\ sends = 0 /\ resumed = FALSE /\ gap = FALSE /\ unav = FALSE

EchoSet == IF ECHO THEN BOOLEAN ELSE {FALSE}

\* a real completion before any cancel (persist_and_push: memory and store)
Complete(c) ==
  /\ phase = "turn" /\ cl[c] = "wait"
  /\ \E e \in EchoSet : echo' = [echo EXCEPT ![c] = e]
  /\ cl' = [cl EXCEPT ![c] = "real"] /\ dconv' = [dconv EXCEPT ![c] = "real"]
  /\ UNCHANGED <<grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav>>

\* user cancel then the next prompt: repair synthesizes every dangling result;
\* FLIP applies the Rejected-arm effects in memory; writes are queued.
Cancel ==
  /\ phase = "turn" /\ \E c \in Clients : cl[c] = "wait"
  /\ cl' = [c \in Clients |-> IF cl[c] = "wait" THEN "synth" ELSE cl[c]]
  /\ txt' \in (IF NOTEXT THEN BOOLEAN ELSE {TRUE})
  /\ didCancel' = TRUE /\ phase' = "cancelled"
  /\ \E sel \in (IF INACT THEN BOOLEAN ELSE {TRUE}) :
     IF FLIP /\ (sel \/ SWITCHW)
       THEN /\ grp' = "abandoned" /\ term' = "cancelled" /\ waitingC' = {}
            /\ pw' = IF ORDER = "h" THEN <<"h", "k", "u">> ELSE <<"k", "h", "u">>
       ELSE /\ UNCHANGED <<grp, term, waitingC>> /\ pw' = <<"h", "u">>
  /\ UNCHANGED <<echo, dconv, dur, dtxt, act, sent, omitted, sends, resumed, gap, unav>>

Write ==
  /\ pw # << >>
  \* KFAIL: the checkpoint write fails; memory stays flipped but settle_native_cancel_ack
  \* sets native.unavailable (in-memory only), so Selected sends in this process refuse
  \* (ReadNativeHistory -> Err, actor/mod.rs:532-533) until restart.
  /\ CASE Head(pw) = "h" -> dconv' = cl /\ UNCHANGED <<dur, dtxt, unav>>
       [] Head(pw) = "k" -> /\ \E ok \in (IF KFAIL THEN BOOLEAN ELSE {TRUE}) :
                                 /\ dur' = IF ok THEN [g |-> grp, t |-> term, w |-> waitingC] ELSE dur
                                 /\ unav' = (unav \/ ~ok)
                            /\ UNCHANGED <<dconv, dtxt>>
       [] Head(pw) = "u" -> dtxt' = txt /\ UNCHANGED <<dconv, dur, unav>>
  /\ pw' = Tail(pw)
  /\ UNCHANGED <<cl, echo, grp, term, waitingC, txt, phase, didCancel, act, sent,
                 omitted, sends, resumed, gap>>

\* a cancel racing a real completion: the real result lands after the
\* synthetic one; dedup keeps the last (real), in memory and store.
Late(c) ==
  /\ LATE /\ pw = << >> /\ phase \in {"cancelled", "sent", "reloaded"} /\ cl[c] = "synth"
  /\ cl' = [cl EXCEPT ![c] = "real"] /\ dconv' = [dconv EXCEPT ![c] = "real"]
  /\ \E e \in EchoSet : echo' = [echo EXCEPT ![c] = e]
  /\ UNCHANGED <<grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav>>

\* process death at any point, then reload from the store
Crash ==
  /\ CRASH /\ ~resumed
  /\ LET rep  == {c \in Clients : dconv[c] = "wait"}
         ids  == CASE LOADPASS = "none"     -> {}
                   [] LOADPASS = "repaired" -> rep
                   [] LOADPASS = "answered" -> {c \in dur.w : TRUE}
         fire == FLIP /\ dur.g = "live" /\ (ids \cap dur.w) # {}
         ck   == IF fire THEN [g |-> "abandoned", t |-> "cancelled", w |-> {}] ELSE dur IN
     /\ cl' = [c \in Clients |-> IF dconv[c] = "wait" THEN "synth" ELSE dconv[c]]
     /\ grp' = ck.g /\ term' = ck.t /\ waitingC' = ck.w /\ dur' = ck
     /\ didCancel' = (didCancel \/ rep # {})
     /\ gap' = (dur.g = "live" /\ \E c \in Clients : dconv[c] = "synth")
  /\ txt' \in (IF NOTEXT THEN {dtxt, TRUE} ELSE {TRUE})
  /\ phase' = "reloaded" /\ pw' = << >> /\ resumed' = TRUE /\ act' = "none" /\ unav' = FALSE
  /\ UNCHANGED <<echo, dconv, dtxt, sent, omitted, sends>>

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
  /\ act' = IF unav THEN "unav" ELSE Decide
  /\ sent' = IF ~unav /\ Decide \in {"cont", "omit"}
               THEN [c \in Clients |-> IF cl[c] = "wait" THEN "none" ELSE cl[c]]
               ELSE [c \in Clients |-> "none"]
  /\ omitted' = (omitted \/ (~unav /\ Decide = "omit"))
  /\ phase' = "sent" /\ sends' = sends + 1
  /\ UNCHANGED <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, pw, didCancel,
                 resumed, gap, unav>>

Next == \/ \E c \in Clients : Complete(c) \/ Late(c)
        \/ Cancel \/ Write \/ Send \/ Crash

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
=============================================================================
