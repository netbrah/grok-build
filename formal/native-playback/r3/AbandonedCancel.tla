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
          LOADSTAMP, LFAIL, FULLW, COMPACTDROP, LQUEUE, LUNAV, REGSTAMP, LATEKEEP,
          REGSPLIT, REGREFUSE, ENC, SHAPE, DEDUP, LEGACY, DUPREAL, COMPGATE, REDECL
\* (J, PR #25 @482405ff) COMPGATE: add30 B. Selected manual run_compact refuses while
\*  native_source_unretained (a lease holds pending evidence, CS/actor/mod.rs:522-529),
\*  SH/session/compaction.rs:802-813. Inactive manual compact is unchanged. Auto
\*  run_compact_only already refused while unretained in every mode (:3227-3231, pre-existing
\*  at 8cbf6bf0). ev is that unretained bit (in-memory; a crash clears it). Neutral (FALSE)
\*  in every older cfg: ev stays FALSE and CompactRefuse never fires.
\* (K, PR #26 @29a8ab69, ff 570d438f; still off c5cb35a7, #25 not merged) REDECL: a later
\*  assistant re-declares a tool-call id (per-declaration scope, add34). tool_call_has_result
\*  and dedup_out_of_run_keep_first walk back to the latest declaring assistant
\*  (ST/conversation.rs:3389, :3410; answered.remove on redeclare). is_late_tool_result
\*  (CS/actor/mutations.rs:938) is the keep-first check shared by push_tool_result :925,
\*  push_model_output :956, push_unreported_model_output :964, and the user-message pushes
\*  (before integrity repair). Neutral (FALSE) in every older cfg: Redeclare never fires.
\*  c23: the new declaration's result is accepted. c24 residual: a late result for the old
\*  call that arrives after the re-declaration is kept as the new call's answer.
\* (I, apex add33 @f530c5e, design) DEDUP: "none" (8cbf6bf0); "bp" (b': dedup_duplicate_tool_
\*  results ST/conversation.rs:3449 also drops an out-of-run result whose id already has one,
\*  keep-first; in-run keep-last unchanged; runs at load state.rs:223 and in the pre-send
\*  integrity pass mutations.rs:702); "a" (push guard at PushToolResult CS/actor/mod.rs:554-556:
\*  any second result for an id is neither persisted nor appended, in-run too); "a_bp" (both).
\*  LEGACY: before the first crash the process runs pre-fix code (dups may reach disk), the
\*  reload runs the fix. DUPREAL: a second real result for an id whose first is real (a true
\*  provider duplicate). dupc/dupr: ids with a synth-first / real-first out-of-run duplicate in
\*  history. kfDrop: a real result was dropped by keep-first (intended); encDrop: an encoder
\*  stripped a real result (unintended).
\* (H, PR #25 @8cbf6bf0) R3 prompt-between: with LATEKEEP the history keeps two results for
\*  one id (stamped synthetic before the prompt, late real after it); dedup never merges them
\*  (run-scoped, ST/conversation.rs:3449-3507). ENC: the encoder of every later request,
\*  "none" (pre-H, no dup tracking), "messages" (ST/conversation/messages.rs: R1 same-role
\*  merge :1160-1167, adjacency cleanup :163-274 run at :1576-1578), "rcg" (Responses :651,
\*  Chat Completions :141, Gemini :128/:176: one output per result, no id dedup),
\*  "native" (native_pending_context ST/conversation/native_search_history.rs:486-517: the
\*  tail after the last assistant becomes one user message, one part per item). SHAPE: "same"
\*  (late real lands before the reply: synthetic, prompt, real merge into one user message) or
\*  "asst" (an assistant reply sits between the prompt and the late real).
\* (G', PR #25 @8cbf6bf0) REGSPLIT: reload and the Selected owner registration are separate
\*  steps. Reload (ChatState::new + bootstrap) keeps load_repaired in memory (lr) and runs
\*  the bootstrap pass only under the switch (mutations.rs:194, Inactive gate :752); a
\*  bootstrap read failure leaves native.unavailable set (LUNAV, :196-197; never cleared in
\*  process). Register runs the load pass only after every refusal check (CS/actor/mod.rs:
\*  1049-1104, pass :1108). REGREFUSE: a registration may be refused (identity/lineage/
\*  read/capacity): no k, no h, no stamp, lr kept, that send fails (act "unav"). Selected
\*  sends after a reload need an accepted registration. Full-history writes may run before it.
\* (G, PR #25 @dde7b6cc) LQUEUE: the registration load pass is queued writes, not an atomic
\*  flip (apply_native_load_cancels CS/actor/mutations.rs:814-851): memory flipped and the
\*  cancelled ids (Waiting -> Unavailable, :778-785) stamped at queue time; k queued (:795-
\*  808), then the stamp rewrite h only if something was stamped (:834-847), same channel,
\*  whatever k does; load_repaired cleared on queue (:848). A crash may fall between them.
\*  Held (gate/unavailable/no checkpoint/cancel_clients Err, :752-767): no k, no stamp, ids
\*  kept in memory only. LUNAV: the load-time checkpoint read may leave native unavailable
\*  (mutations.rs:196-197), so the registration pass is Held. REGSTAMP: "queued" (as
\*  implemented: stamp only the ids k cancels) or "all" (candidate fix: at the Selected
\*  registration stamp every load_repaired id and persist it, whatever write_native_cancel
\*  returns). LATEKEEP: a late real result keeps the earlier stamped synthetic when a prompt
\*  sits between them (push_message appends at the end, mod.rs:554-556, mutations.rs:1108-
\*  1112; dedup only scans the ToolResult run right after the assistant, conversation.rs:
\*  3449-3507), so the stamp survives; with no prompt the late result joins the run and
\*  dedup drops the stamped synthetic (the pre-G Late).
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
          stp, dstp, nock, nc, lpReal, lpm, lpAll, lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, cstag, rd, rdup

vars == <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw,
          didCancel, act, sent, omitted, sends, resumed, gap, unav,
          stp, dstp, nock, nc, lpReal, lpm, lpAll, lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, cstag, rd, rdup>>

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
  /\ ev \in BOOLEAN /\ cstag \in BOOLEAN
  /\ rd \subseteq Clients /\ rdup \subseteq Clients

Init ==
  /\ cl = [c \in Clients |-> "wait"] /\ dconv = cl /\ echo = [c \in Clients |-> FALSE]
  /\ grp = "live" /\ term = "none" /\ waitingC = Clients
  /\ dur = [g |-> "live", t |-> "none", w |-> Clients]
  /\ txt = FALSE /\ dtxt = FALSE /\ phase = "turn" /\ pw = << >>
  /\ didCancel = FALSE /\ act = "none" /\ sent = [c \in Clients |-> "none"]
  /\ omitted = FALSE /\ sends = 0 /\ resumed = FALSE /\ gap = FALSE /\ unav = FALSE
  /\ stp = {} /\ dstp = {} /\ nock = FALSE /\ nc = 0 /\ lpReal = FALSE /\ lpm = FALSE /\ lpAll = FALSE
  /\ lr = {} /\ lrr = {} /\ reg = TRUE /\ dup = "no" /\ wire = "none"
  /\ dupc = {} /\ dupr = {} /\ kfDrop = FALSE /\ encDrop = FALSE
  /\ ev = FALSE /\ cstag = FALSE
  /\ rd = {} /\ rdup = {}

EchoSet == IF ECHO THEN BOOLEAN ELSE {FALSE}

\* a real completion before any cancel (persist_and_push: memory and store)
Complete(c) ==
  /\ phase = "turn" /\ cl[c] = "wait"
  /\ \E e \in EchoSet : echo' = [echo EXCEPT ![c] = e]
  /\ cl' = [cl EXCEPT ![c] = "real"] /\ dconv' = [dconv EXCEPT ![c] = "real"]
  /\ UNCHANGED <<grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll, lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, cstag, rd, rdup>>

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
                 dstp, nc, lpReal, lpm, lpAll, lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, cstag, rd, rdup>>

Write ==
  /\ pw # << >>
  \* KFAIL: the checkpoint write fails; memory stays flipped but settle_native_cancel_ack
  \* sets native.unavailable (in-memory only), so Selected sends in this process refuse
  \* (ReadNativeHistory -> Err, actor/mod.rs:532-533) until restart.
  /\ CASE Head(pw) = "h" -> dconv' = cl /\ dstp' = stp /\ UNCHANGED <<dur, dtxt, unav>>
       [] Head(pw) = "lk" -> dur' = [g |-> "abandoned", t |-> "cancelled", w |-> {}]
                             /\ UNCHANGED <<dconv, dtxt, dstp, unav>>
       [] Head(pw) = "lkf" -> unav' = TRUE /\ UNCHANGED <<dconv, dur, dtxt, dstp>>
       [] Head(pw) = "k" -> /\ \E ok \in (IF KFAIL THEN BOOLEAN ELSE IF BR = "D" THEN {FALSE} ELSE {TRUE}) :
                                 /\ dur' = IF ok THEN [g |-> grp, t |-> term, w |-> waitingC] ELSE dur
                                 /\ unav' = (unav \/ ~ok)
                            /\ UNCHANGED <<dconv, dtxt, dstp>>
       [] Head(pw) = "u" -> dtxt' = txt /\ UNCHANGED <<dconv, dur, unav, dstp>>
  /\ pw' = Tail(pw)
  /\ UNCHANGED <<cl, echo, grp, term, waitingC, txt, phase, didCancel, act, sent,
                 omitted, sends, resumed, gap, stp, nock, nc, lpReal, lpm, lpAll, lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, cstag, rd, rdup>>

\* a cancel racing a real completion: the real result lands after the
\* synthetic one; dedup keeps the last (real), in memory and store.
NewCode  == ~(LEGACY /\ nc = 0)
DMode    == IF NewCode THEN DEDUP ELSE "none"
Guarded  == DMode \in {"a", "a_bp"}
\* the load-time view under b' (keep-first over out-of-run duplicates, state.rs:223)
DV == [c \in Clients |-> IF DEDUP \in {"bp", "a_bp"} /\ c \in dupc THEN "synth" ELSE dconv[c]]

Late(c) ==
  /\ LATE /\ pw = << >> /\ phase \in {"cancelled", "sent", "reloaded"} /\ cl[c] = "synth" /\ c \notin rd
  /\ IF LATEPOST THEN TRUE ELSE nc = 0
  /\ LET outrun  == LATEKEEP /\ txt
         track   == ENC # "none" /\ outrun
         replied == phase = "sent" /\ act \in {"cont", "omit", "plain"} IN
     /\ track => (IF SHAPE = "asst" THEN replied ELSE ~replied)
     /\ IF Guarded
          \* I (a): the second result is dropped at the push site; the stamped synthetic stays
          THEN /\ kfDrop' = TRUE
               /\ UNCHANGED <<cl, dconv, echo, stp, dstp, dup, dupc>>
          ELSE /\ cl' = [cl EXCEPT ![c] = "real"] /\ dconv' = [dconv EXCEPT ![c] = "real"]
               /\ \E e \in EchoSet : echo' = [echo EXCEPT ![c] = e]
               \* dedup keeps the late real item, which carries no stamp (ST/conversation.rs:3363-3366)
               /\ LET keep == MUT = "keepstamp" \/ outrun IN
                  /\ stp' = IF keep THEN stp ELSE stp \ {c}
                  /\ dstp' = IF keep THEN dstp ELSE dstp \ {c}
               \* H: the prompt-between duplicate, by shape (a reply exists iff a request went out)
               /\ dup' = IF track THEN SHAPE ELSE dup
               /\ dupc' = IF outrun /\ (ENC # "none" \/ DEDUP # "none") THEN dupc \cup {c} ELSE dupc
               /\ UNCHANGED kfDrop
  /\ UNCHANGED <<grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, nock, nc, lpReal, lpm, lpAll, lr, lrr, reg, wire,
                 dupr, encDrop, ev, cstag, rd, rdup>>

\* I: a second real result for an id whose first result is real (true provider duplicate)
RealDup(c) ==
  /\ DUPREAL /\ pw = << >> /\ phase \in {"cancelled", "sent", "reloaded"} /\ cl[c] = "real"
  /\ nc = 0 /\ c \notin dupr
  /\ LET outrun  == LATEKEEP /\ txt
         track   == ENC # "none" /\ outrun
         replied == phase = "sent" /\ act \in {"cont", "omit", "plain"} IN
     /\ track => (IF SHAPE = "asst" THEN replied ELSE ~replied)
     /\ IF Guarded \/ ~outrun
          THEN UNCHANGED <<dup, dupr>>        \* guarded, or in-run keep-last (real replaces real)
          ELSE /\ dup' = IF track THEN SHAPE ELSE dup
               /\ dupr' = dupr \cup {c}
  /\ UNCHANGED <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll,
                 lr, lrr, reg, wire, dupc, kfDrop, encDrop, ev, cstag, rd, rdup>>

\* I (b'): the integrity pass before every request build drops out-of-run duplicates,
\* keeping the first result (and its stamp); persisted by replace_history (mutations.rs:131-135)
Clean ==
  /\ NewCode /\ DEDUP \in {"bp", "a_bp"} /\ (dupc \cup dupr) # {} /\ pw = << >>
  /\ cl' = [c \in Clients |-> IF c \in dupc THEN "synth" ELSE cl[c]]
  /\ dconv' = [c \in Clients |-> IF c \in dupc THEN "synth" ELSE dconv[c]]
  /\ kfDrop' = (kfDrop \/ dupc # {})
  /\ dup' = "no" /\ dupc' = {} /\ dupr' = {}
  /\ UNCHANGED <<echo, grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll,
                 lr, lrr, reg, wire, encDrop, ev, cstag, rd, rdup>>

\* process death at any point, then reload from the store
CrashA ==
  /\ ~REGSPLIT /\ CRASH /\ nc < MAXCRASH
  /\ LET rep    == {c \in Clients : DV[c] = "wait"}
         marked == {c \in dstp : MUT = "keepstamp" \/ DV[c] = "synth"}
                   \cup (IF MUT = "textstamp" THEN {c \in Clients : DV[c] = "real" /\ echo[c]} ELSE {})
         ids  == CASE LOADPASS = "none"     -> {}
                   [] LOADPASS = "repaired" -> rep
                   [] LOADPASS = "answered" -> {c \in dur.w : TRUE}
                   [] LOADPASS = "marked"   -> rep \cup marked
         \* cancel_clients acts only on ids still Waiting under a LivePending group (cancel_target)
         can  == FLIP /\ dur.g = "live" /\ (ids \cap dur.w) # {}
         base == IF STAMP = "off" THEN {}
                 ELSE dstp \cup (IF LOADSTAMP = "any" \/ SWITCHW THEN rep ELSE {})
         modes == IF ~LQUEUE THEN {"ok"}
                    ELSE {"ok"} \cup (IF (can /\ BR = "B") \/ (LUNAV /\ ids # {}) THEN {"held"} ELSE {})
                                \cup (IF can /\ (BR = "D" \/ LFAIL) THEN {"kfail"} ELSE {}) IN
     \* pre-G (~LQUEUE): okl, the atomic load flip may fail (BOOLEAN keeps r3B's search order)
     \E okl \in (IF ~LQUEUE /\ can /\ (BR \in {"B", "D"} \/ LFAIL) THEN BOOLEAN ELSE {TRUE}) :
     \E md \in modes :
     LET q    == LQUEUE /\ can /\ md # "held"
         fire == IF LQUEUE THEN q ELSE can /\ okl
         ck   == IF fire THEN [g |-> "abandoned", t |-> "cancelled", w |-> {}] ELSE dur
         nst  == IF ~LQUEUE \/ STAMP = "off" THEN {}
                 ELSE IF REGSTAMP = "all" THEN ids \cap rep
                 ELSE IF q THEN ids \cap dur.w ELSE {}
         newst == {c \in nst \ base : DV[c] # "real"} IN
     /\ cl' = [c \in Clients |-> IF DV[c] = "wait" THEN "synth" ELSE DV[c]]
     /\ grp' = ck.g /\ term' = ck.t /\ waitingC' = ck.w
     /\ dur' = IF LQUEUE THEN dur ELSE ck
     /\ pw' = (IF q THEN <<IF md = "kfail" THEN "lkf" ELSE "lk">> ELSE << >>)
              \o (IF newst # {} THEN <<"h">> ELSE << >>)
     /\ didCancel' = (didCancel \/ rep # {})
     /\ gap' = (dur.g = "live" /\ \E c \in Clients : DV[c] = "synth")
     /\ unav' = IF LQUEUE THEN md = "held" ELSE (can /\ ~okl)
     /\ lpReal' = (lpReal \/ (fire /\ \E c \in ids \cap dur.w : DV[c] = "real"))
     /\ lpm' = (lpm \/ (fire /\ (rep \cap dur.w) = {}))
     /\ lpAll' = (lpAll \/ (fire /\ \A c \in Clients : DV[c] = "real"))
     /\ stp' = base \cup newst
  /\ txt' \in (IF NOTEXT THEN {dtxt, TRUE} ELSE {TRUE})
  /\ phase' = "reloaded" /\ resumed' = TRUE /\ act' = "none"
  /\ nock' = FALSE /\ nc' = nc + 1
  /\ ev' = FALSE
  /\ UNCHANGED <<echo, dconv, dtxt, sent, omitted, sends, dstp, lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, cstag, rd, rdup>>

\* the queued load pass (apply_native_load_cancels, mutations.rs:814-851) over ids with
\* repaired-now subset rp; base/cur = in-memory stamps/results; u0 = native.unavailable
LoadPass(ids, rp, base, cur, u0) ==
  LET can   == FLIP /\ dur.g = "live" /\ (ids \cap dur.w) # {}
      modes == IF u0 \/ ids = {} THEN {"held"}
               ELSE {"ok"} \cup (IF can /\ BR = "B" THEN {"held"} ELSE {})
                           \cup (IF can /\ (BR = "D" \/ LFAIL) THEN {"kfail"} ELSE {}) IN
  \E md \in modes :
  LET q     == can /\ md # "held"
      ck    == IF q THEN [g |-> "abandoned", t |-> "cancelled", w |-> {}] ELSE dur
      nst   == IF STAMP = "off" THEN {}
               ELSE IF REGSTAMP = "all" /\ ids # {} THEN ids \cap rp
               ELSE IF q THEN ids \cap dur.w ELSE {}
      newst == {c \in nst \ base : cur[c] # "real"} IN
  /\ grp' = ck.g /\ term' = ck.t /\ waitingC' = ck.w /\ dur' = dur
  /\ pw' = (IF q THEN <<IF md = "kfail" THEN "lkf" ELSE "lk">> ELSE << >>)
           \o (IF newst # {} THEN <<"h">> ELSE << >>)
  \* "held" only via u0, an empty pass, or cancel_clients Err (B, sets unavailable :764-766)
  /\ unav' = (u0 \/ (can /\ md = "held"))
  \* Held keeps load_repaired; NoTarget / Queued clear it (:827-848)
  /\ lr' = IF md = "held" THEN ids ELSE {}
  /\ lrr' = IF md = "held" THEN rp ELSE {}
  /\ lpReal' = (lpReal \/ (q /\ \E c \in ids \cap dur.w : cur[c] = "real"))
  /\ lpm' = (lpm \/ (q /\ (rp \cap dur.w) = {}))
  /\ lpAll' = (lpAll \/ (q /\ \A c \in Clients : cur[c] = "real"))
  /\ stp' = base \cup newst

\* G': reload alone; the registration pass is Register
CrashS ==
  /\ REGSPLIT /\ CRASH /\ nc < MAXCRASH
  /\ LET rep    == {c \in Clients : DV[c] = "wait"}
         marked == {c \in dstp : DV[c] = "synth"}
         ids    == rep \cup marked
         ncl    == [c \in Clients |-> IF DV[c] = "wait" THEN "synth" ELSE DV[c]]
         base   == IF STAMP = "off" THEN {}
                   ELSE dstp \cup (IF LOADSTAMP = "any" \/ SWITCHW THEN rep ELSE {}) IN
     /\ cl' = ncl
     /\ didCancel' = (didCancel \/ rep # {})
     /\ gap' = (dur.g = "live" /\ \E c \in Clients : DV[c] = "synth")
     /\ \E lu \in (IF LUNAV /\ ids # {} THEN BOOLEAN ELSE {FALSE}) :
        IF SWITCHW
          THEN LoadPass(ids, rep, base, ncl, lu)      \* bootstrap pass, gate open
          ELSE /\ grp' = dur.g /\ term' = dur.t /\ waitingC' = dur.w /\ dur' = dur
               /\ pw' = << >> /\ unav' = lu /\ lr' = ids /\ lrr' = rep /\ stp' = base
               /\ UNCHANGED <<lpReal, lpm, lpAll>>
  /\ reg' = FALSE
  /\ txt' \in (IF NOTEXT THEN {dtxt, TRUE} ELSE {TRUE})
  /\ phase' = "reloaded" /\ resumed' = TRUE /\ act' = "none"
  /\ nock' = FALSE /\ nc' = nc + 1
  /\ ev' = FALSE
  /\ UNCHANGED <<echo, dconv, dtxt, sent, omitted, sends, dstp, dup, wire, dupc, dupr, kfDrop, encDrop, cstag, rd, rdup>>

\* G': the Selected owner registration (mod.rs:1039-1114): refused before the pass, or
\* accepted and the pass runs over the kept ids
Register ==
  /\ REGSPLIT /\ ~reg /\ pw = << >>
  /\ \/ /\ REGREFUSE /\ sends < MaxSends
        /\ act' = "unav" /\ sent' = [c \in Clients |-> "none"] /\ sends' = sends + 1
        /\ phase' = "sent"
        /\ ev' = ev
        /\ UNCHANGED <<grp, term, waitingC, dur, pw, unav, lr, lrr, lpReal, lpm, lpAll, stp, reg>>
     \/ /\ LoadPass(lr, lrr, stp, cl, unav)
        /\ reg' = TRUE
        /\ ev' \in (IF COMPGATE THEN BOOLEAN ELSE {FALSE})
        /\ UNCHANGED <<act, sent, sends, phase>>
  /\ UNCHANGED <<cl, echo, dconv, txt, dtxt, didCancel, omitted, resumed, gap, dstp, nock, nc, dup, wire,
                 dupc, dupr, kfDrop, encDrop, cstag, rd, rdup>>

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
  /\ sends < MaxSends /\ pw = << >> /\ reg
  /\ \/ phase \in {"cancelled", "reloaded"}
     \/ phase = "turn" /\ Answered = Clients     \* normal continuation, no cancel
     \/ phase = "sent" /\ dup # "no"              \* H: the next turn after the duplicate
  /\ (NewCode /\ DEDUP \in {"bp", "a_bp"}) => (dupc \cup dupr) = {}   \* I: b' runs first (Clean)
  /\ act' = IF unav THEN "unav" ELSE IF nock THEN "plain" ELSE Decide
  \* H: what the encoder ships for the duplicate id on this request
  /\ wire' = IF rd # {} /\ ENC # "none" /\ act' \notin {"err", "unav"} THEN "orphan_400"
             ELSE IF dup = "no" \/ act' \in {"err", "unav"} THEN "none"
             ELSE CASE ENC = "messages" /\ dup = "same" -> "dup_400"     \* both blocks in one user msg (set-based adjacency keeps both)
                    [] ENC = "messages" /\ dup = "asst" -> IF dupc # {} \/ ~DUPREAL THEN "loss" ELSE "none"      \* real stripped as non-adjacent (:222-271), synthetic kept
                    [] ENC = "rcg"                      -> "dup_ok"      \* both outputs shipped; provider reaction not probed
                    [] ENC = "native" /\ dup = "same"   -> "dup_400"     \* two tool_result parts, one id, Messages wire
                    [] ENC = "native" /\ dup = "asst"   -> "orphan_400"  \* tail = [real] after a reply with no tool_use
                    [] OTHER -> "none"
  /\ sent' = IF ~unav /\ ~nock /\ Decide \in {"cont", "omit"}
               THEN [c \in Clients |-> IF cl[c] = "wait" THEN "none" ELSE cl[c]]
               ELSE [c \in Clients |-> "none"]
  /\ omitted' = (omitted \/ (~unav /\ ~nock /\ Decide = "omit"))
  /\ phase' = "sent" /\ sends' = sends + 1
  /\ UNCHANGED <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, pw, didCancel,
                 resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll, lr, lrr, reg, dup,
                 dupc, dupr, kfDrop, ev, cstag, rd, rdup>>
  /\ encDrop' = (encDrop \/ wire' = "loss")

\* a later full-history write of the in-memory conversation (stamps ride along)
FullWrite ==
  /\ FULLW /\ pw = << >> /\ phase # "turn"
  /\ LET nd == IF COMPACTDROP THEN {} ELSE stp IN
     /\ (dconv # cl \/ dstp # nd)
     /\ dconv' = cl /\ dstp' = nd
  /\ UNCHANGED <<cl, echo, grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, nock, nc, lpReal, lpm, lpAll, lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, cstag, rd, rdup>>

\* add30 B: Selected manual compact refuses while unretained (compaction.rs:802-813).
\* Other full-history writes (FullWrite: integrity, prune, Inactive compact) are unchanged.
CompactRefuse ==
  /\ COMPGATE /\ ev /\ pw = << >> /\ reg /\ phase # "turn"
  /\ cstag' = TRUE
  /\ UNCHANGED <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll,
                 lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, rd, rdup>>

\* pending evidence is admitted / the lease is retained (unretained becomes false)
Retain ==
  /\ COMPGATE /\ ev /\ pw = << >>
  /\ ev' = FALSE
  /\ UNCHANGED <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll,
                 lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, cstag, rd, rdup>>


\* K: a later assistant re-declares an already-answered id (add34, c23/c24 @29a8ab69).
\* The new declaration is unanswered; tool_call_has_result returns FALSE (walk hits the
\* new assistant). Persisted immediately (push_assistant_response).
Redeclare(c) ==
  /\ REDECL /\ pw = << >> /\ phase \in {"cancelled", "sent", "reloaded"}
  /\ cl[c] # "wait" /\ c \notin rd /\ txt
  /\ rd' = rd \cup {c}
  /\ UNCHANGED <<cl, echo, dconv, grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll,
                 lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, cstag, rdup>>

\* c23 / c24: the first result for the new declaration is accepted, even under (a).
\* If it is a late result for the *old* call, it is still kept as the new call's answer (c24).
\* The earlier result stays in history (rdup); cl becomes the latest result.
LateRedecl(c) ==
  /\ REDECL /\ LATE /\ c \in rd /\ pw = << >> /\ phase \in {"cancelled", "sent", "reloaded"}
  /\ cl' = [cl EXCEPT ![c] = "real"] /\ dconv' = [dconv EXCEPT ![c] = "real"]
  /\ \E e \in EchoSet : echo' = [echo EXCEPT ![c] = e]
  /\ rd' = rd \ {c} /\ rdup' = rdup \cup {c}
  /\ UNCHANGED <<grp, term, waitingC, dur, txt, dtxt, phase, pw, didCancel, act,
                 sent, omitted, sends, resumed, gap, unav, stp, dstp, nock, nc, lpReal, lpm, lpAll,
                 lr, lrr, reg, dup, wire, dupc, dupr, kfDrop, encDrop, ev, cstag>>

Next == \/ \E c \in Clients : Complete(c) \/ Late(c) \/ RealDup(c) \/ Redeclare(c) \/ LateRedecl(c)
        \/ Clean
        \/ Cancel \/ Write \/ Send \/ CrashA \/ CrashS \/ Register \/ FullWrite
        \/ CompactRefuse \/ Retain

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
\* ---- G' (8cbf6bf0) -----------------------------------------------------------
\* a refused registration (act "unav" with native available) leaves load_repaired kept
W_NoRefuseKeep    == ~(act = "unav" /\ ~unav /\ ~reg /\ lr # {})
\* ... and a later accepted registration in the same process still cancels on disk
\* ---- H (R3 prompt-between duplicate) ------------------------------------------
No400FromDup       == wire \notin {"dup_400", "orphan_400"}
NoSilentRealLoss   == wire # "loss"
NoDupResultShipped == wire \notin {"dup_ok", "dup_400"}
W_NoDupHist        == dup = "no"
W_NoCompactRefuse  == ~cstag
W_NoRedeclGap       == rd = {}
W_NoRedeclDup       == rdup = {}
\* ---- I (add33 keep-first) -----------------------------------------------------
\* a real result is only ever dropped by keep-first for an id that already had a result
NoSilentRealLossKF        == ~encDrop
\* informational, expected VIOLATED under keep-first: every real result reaches the provider
RealResultReachesProvider == ~kfDrop /\ ~encDrop
\* after the upgrade reload, no request ships a duplicate, an orphan, or an encoder loss
LegacyHealed == (nc >= 1 /\ act \in {"cont", "omit", "plain"}) => wire = "none"
W_NoRefuseResolve == ~(act = "unav" /\ ~unav /\ reg /\ dur.g = "abandoned" /\ dur.t = "cancelled")
=============================================================================
