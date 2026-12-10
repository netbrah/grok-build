----------------------------- MODULE FormLatchRelease ------------------------------
(* VARIANT of FormLatch.tla (separate module; FormLatch unchanged): Compact may RELEASE the inherited prefix,  *)
(* as the server-compaction path does: prefix_released=true, the inherited prefix is not re-pinned            *)
(* (compaction.rs:1494-1501@8b871f3c); the other path re-pins it (compaction.rs:1070,2955-2975@8b871f3c).     *)
(* kp-u4 gate: apex ruling 8 (HANDOFF-apex-harness.md:154-176@964cfc5, øp    *)
(* 05:56 ET "take ruling 8 exactly as written"), rulings 9, 10, 13 (@04ae062: *)
(* 201,213,241), brief campaigns/native-playback/briefs/kp-u4-cutover-policy  *)
(* .md@6caad71. Cross-turn FORM of retained Discovery items and the thinking  *)
(* blocks bound to them (ant-harness F3 @cdf95a2, @f0ee384).                 *)
(* One Turn = the first request of a prompt turn (mode decided, cut applied); *)
(* Continue = a later request of the same prompt (open tool loop, mode sticky *)
(* turn.rs:2773,2990-3011@5b1fcd2d).                                         *)
(* Code facts @5b1fcd2d:                                                     *)
(*  selector   switch_projection.rs:227-246                                  *)
(*  encode     Selected: server kinds raw (messages.rs:1361-1385), else D2   *)
(*             (:1394-1460); Responses: text (responses.rs:768) = converted  *)
(*  thinking   replayed verbatim on Messages (messages.rs:300-322,342-386);  *)
(*             other-model suppressed by R8, owner-None NOT suppressed       *)
(*             (:1526-1537,1136-1146)                                        *)
(*  compaction full cut: for_compaction() empties recent_messages            *)
(*             (compaction_utils.rs:860-874,:868); fork child re-pins the    *)
(*             inherited prefix verbatim (compaction.rs:578-595,:2612-2625)  *)
(*  boundary   history_boundary = {items, digest} of the last Selected commit*)
(*             (persistence.rs:1669-1689; set :583,1264,1514; actor/mod.rs:  *)
(*             1138,1273,1356,1452); no writer clears it on an Inactive send *)
(* FIX: "demote" (kp-u4 ruling 2 only) | "latch" (ruling 8: d2_sent_since_cut *)
(*      + thinking cut) | "item" (per-item forms, mixes allowed, + cut)      *)
(* MUT (mutants of "latch"): "none" | "noClear" | "noSet" | "noCut" |        *)
(*      "clearOnSwitch" | "resumeLoses" | "freshChild" (r9 off) |            *)
(*      "clearIgnoresPrefix" (r10 off) | "unsticky" (mode re-decided mid-turn)*)
(* LATCHSRC: "flag" (new persisted bit) | "boundary" (derived: Discovery past *)
(*      history_boundary.items)                                              *)
(* DSC: Discovery survives compaction (FALSE = code; TRUE = fork comments)   *)
(* ORPHAN: an owner-None reasoning block can arrive (resume / splice)        *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS FIX, MUT, LATCHSRC, FORK, DSC, ORPHAN, MaxItems, MaxTurns
ASSUME FIX \in {"demote", "latch", "item"}
ASSUME MUT \in {"none", "noClear", "noSet", "noCut", "clearOnSwitch", "resumeLoses",
                "freshChild", "clearIgnoresPrefix", "unsticky"}
ASSUME LATCHSRC \in {"flag", "boundary"} /\ FORK \in BOOLEAN /\ DSC \in BOOLEAN /\ ORPHAN \in BOOLEAN

Backends == {"msgs", "resp"}
Idx == 1..MaxItems
NoForms == [i \in Idx |-> "none"]

VARIABLES row, its, th, d2SentSinceCut, recorded, bnd, fresh, cutAll, curMode, inPrompt,
          lastSend, lastAct, prevD2, turns, compacts, rawReturns, everBlocked, forked,
          resumed, f6, ps
vars == <<row, its, th, d2SentSinceCut, recorded, bnd, fresh, cutAll, curMode, inPrompt,
          lastSend, lastAct, prevD2, turns, compacts, rawReturns, everBlocked, forked,
          resumed, f6, ps>>

NoSend == [ok |-> FALSE, b |-> "none", mode |-> "none", f |-> NoForms, d2raw |-> FALSE,
           rawd2 |-> FALSE, rawd2Uncut |-> FALSE, sigBad |-> FALSE, rawSplit |-> FALSE,
           exempt |-> FALSE, latched |-> FALSE, gap |-> FALSE, litGap |-> FALSE,
           openCut |-> FALSE, orphanSent |-> FALSE]

Init ==
  /\ row \in [b : Backends, sst : BOOLEAN] /\ its = << >> /\ th = << >>
  /\ d2SentSinceCut = FALSE /\ recorded = TRUE /\ bnd = 0 /\ fresh = FALSE /\ cutAll = FALSE
  /\ curMode = "none" /\ inPrompt = FALSE /\ lastSend = NoSend /\ lastAct = "init"
  /\ prevD2 = FALSE /\ turns = 0 /\ compacts = 0 /\ rawReturns = 0 /\ everBlocked = FALSE
  /\ forked = FALSE /\ resumed = "no" /\ f6 = "no" /\ ps = FALSE

HasCli == \E i \in 1..Len(its) : its[i].k = "cli"
Latched == IF LATCHSRC = "flag" THEN d2SentSinceCut ELSE Len(its) > bnd
D2Installed == \E i \in 1..Len(its) : its[i].wasD2

SelPred(searchable, latchIn) ==
  /\ row.b = "msgs" /\ row.sst /\ searchable
  /\ (FIX \in {"demote", "latch"} => ~HasCli)
  /\ (FIX = "latch" /\ latchIn => FALSE)

FormOf(md, i) ==
  IF md = "Selected" /\ its[i].k = "srv"
    THEN (IF FIX = "item" /\ its[i].last = "d2" THEN "d2" ELSE "raw")
    ELSE "d2"

CutOn == FIX \in {"latch", "item"} /\ MUT # "noCut"

\* index of the newest kept (uncut) block before j
PrevKept(t, j) == LET s == {x \in 1..(j - 1) : ~t[x].cut} IN
                  IF s = {} THEN 0 ELSE CHOOSE x \in s : \A y \in s : y <= x

\* one request. first = prompt start (mode decided, cut allowed)
Send(first, searchable, searched) ==
  LET md0 == IF SelPred(searchable, Latched) THEN "Selected" ELSE "Inactive"
      md == IF first \/ MUT = "unsticky" THEN md0 ELSE curMode
      n == Len(its)
      f == [i \in Idx |-> IF i <= n THEN FormOf(md, i) ELSE "none"]
      changed == {i \in 1..n : its[i].last # "none" /\ its[i].last # f[i]}
      rd == {i \in changed : its[i].last = "raw"}
      dr == {i \in changed : its[i].last = "d2"}
      firstRd == IF rd = {} THEN MaxItems + 1 ELSE CHOOSE i \in rd : \A j \in rd : i <= j
      th0 == IF first THEN [j \in 1..Len(th) |-> [th[j] EXCEPT !.open = FALSE]] ELSE th
      th1 == IF CutOn /\ rd # {}
               THEN [j \in 1..Len(th0) |-> IF th0[j].pos >= firstRd
                                            THEN [th0[j] EXCEPT !.cut = TRUE] ELSE th0[j]]
               ELSE th0
      replay == row.b = "msgs"
      kept(j) == ~th1[j].cut
      sig == replay /\ \E j \in 1..Len(th1) : kept(j) /\ ~th1[j].orph /\
               \E i \in 1..th1[j].pos : i # th1[j].own /\ th1[j].snap[i] # f[i]
      rsplit == replay /\ \E j \in 1..Len(th1) : kept(j) /\ th1[j].own > 0 /\
               its[th1[j].own].wasRaw /\ f[th1[j].own] = "d2"
      uncut == replay /\ rd # {} /\ \E j \in 1..Len(th1) : kept(j) /\ th1[j].pos >= firstRd
      gap == replay /\ \E j \in 1..Len(th1) : kept(j) /\ ~th1[j].orph /\ PrevKept(th1, j) # th1[j].pred
      lit == \E a, b, c \in 1..Len(th1) : a < b /\ b < c /\ kept(a) /\ ~kept(b) /\ kept(c)
      ocut == \E j \in 1..Len(th1) : th1[j].open /\ th1[j].cut /\ ~th[j].cut
      orphS == replay /\ \E j \in 1..Len(th1) : kept(j) /\ th1[j].orph
      adm == row.sst /\ searchable
      grows == searched /\ adm /\ n < MaxItems /\ row.b \in Backends
      k == IF row.b = "msgs" THEN "srv" ELSE "cli"
      its1 == [i \in 1..n |-> [its[i] EXCEPT !.last = f[i], !.wasRaw = (@ \/ f[i] = "raw"),
                                             !.wasD2 = (@ \/ f[i] = "d2")]]
      \* a new item is not yet sent: its first send fixes its form (as-returned raw only
      \* binds its own post-search thinking, the ruling-7 split, NoOwnSplit)
      its2 == IF grows THEN Append(its1, [k |-> k, last |-> "none", wasRaw |-> FALSE,
                                          wasD2 |-> FALSE, inh |-> FALSE]) ELSE its1
      snapNew == [i \in Idx |-> IF i <= n THEN f[i] ELSE IF i = n + 1 /\ grows THEN "raw" ELSE "none"]
      blk == [pos |-> Len(its2), own |-> IF grows THEN n + 1 ELSE 0, snap |-> snapNew,
              cut |-> FALSE, inh |-> FALSE, open |-> TRUE, orph |-> FALSE,
              pred |-> PrevKept(Append(th1, [cut |-> FALSE]), Len(th1) + 1)]
      th2 == IF replay THEN Append(th1, blk) ELSE th1
      conv == md = "Inactive" /\ n > 0
  IN
  /\ its' = its2 /\ th' = th2 /\ curMode' = md
  /\ lastSend' = [ok |-> TRUE, b |-> row.b, mode |-> md, f |-> f, d2raw |-> dr # {},
                  rawd2 |-> rd # {}, rawd2Uncut |-> uncut, sigBad |-> sig, rawSplit |-> rsplit,
                  exempt |-> fresh /\ cutAll, latched |-> Latched, gap |-> gap,
                  litGap |-> lit, openCut |-> ocut, orphanSent |-> orphS]
  /\ d2SentSinceCut' = IF MUT = "noSet" THEN d2SentSinceCut ELSE (d2SentSinceCut \/ conv)
  /\ bnd' = IF md = "Selected" THEN Len(its2) ELSE bnd
  /\ fresh' = FALSE /\ UNCHANGED cutAll
  /\ rawReturns' = rawReturns + (IF dr # {} THEN 1 ELSE 0)
  /\ everBlocked' = (everBlocked \/ (FIX = "latch" /\ md = "Inactive" /\ SelPred(searchable, FALSE)))
  /\ prevD2' = d2SentSinceCut /\ lastAct' = "send"
  /\ f6' = IF f6 = "compacted" THEN "sent" ELSE f6

\* the tool surface is prepared once per prompt (turn.rs:2730-2735): searchable is fixed
Turn == /\ ~inPrompt /\ turns < MaxTurns /\ turns' = turns + 1 /\ inPrompt' = TRUE
        /\ \E s, q \in BOOLEAN : Send(TRUE, s, q) /\ ps' = s
        /\ UNCHANGED <<row, recorded, compacts, forked, resumed>>
Continue == /\ inPrompt /\ turns < MaxTurns /\ turns' = turns + 1 /\ UNCHANGED ps
            /\ \E q \in BOOLEAN : Send(FALSE, ps, q)
            /\ UNCHANGED <<row, recorded, compacts, forked, resumed, inPrompt>>
EndPrompt == /\ inPrompt /\ inPrompt' = FALSE /\ lastAct' = "end" /\ prevD2' = d2SentSinceCut
             /\ UNCHANGED <<ps, row, its, th, d2SentSinceCut, recorded, bnd, fresh, cutAll, curMode,
                            lastSend, turns, compacts, rawReturns, everBlocked, forked, resumed, f6>>

\* model switch / Responses round trip / tool-list drop all land between prompts
Switch ==
  /\ ~inPrompt /\ \E r \in [b : Backends, sst : BOOLEAN] : r # row /\ row' = r
  /\ d2SentSinceCut' = IF MUT = "clearOnSwitch" THEN FALSE ELSE d2SentSinceCut
  /\ prevD2' = d2SentSinceCut /\ lastAct' = "switch"
  /\ UNCHANGED <<ps, its, th, recorded, bnd, fresh, cutAll, curMode, inPrompt, lastSend, turns,
                 compacts, rawReturns, everBlocked, forked, resumed, f6>>

\* resume of a PRE-PORT session: no recorded flag, Discovery present -> counts as set
ResumePre ==
  /\ resumed = "no" /\ turns = 0 /\ resumed' = "pre"
  /\ \E nk \in 1..MaxItems, srvOnly \in BOOLEAN, orph \in BOOLEAN :
       /\ its' = [i \in 1..nk |-> [k |-> IF srvOnly \/ i > 1 THEN "srv" ELSE "cli", last |-> "d2",
                                   wasRaw |-> FALSE, wasD2 |-> TRUE, inh |-> FALSE]]
       /\ th' = <<[pos |-> nk, own |-> 0, snap |-> [i \in Idx |-> IF i <= nk THEN "d2" ELSE "none"],
                   cut |-> FALSE, inh |-> FALSE, open |-> FALSE, orph |-> ORPHAN /\ orph, pred |-> 0]>>
  /\ recorded' = FALSE
  /\ d2SentSinceCut' = IF MUT = "resumeLoses" THEN FALSE ELSE TRUE
  /\ bnd' = 0 /\ prevD2' = d2SentSinceCut /\ lastAct' = "resumePre"
  /\ UNCHANGED <<ps, row, fresh, cutAll, curMode, inPrompt, lastSend, turns, compacts, rawReturns,
                 everBlocked, forked, f6>>

\* resume of a POST-PORT session: the persisted flag is restored as recorded
ResumePost ==
  /\ ~inPrompt /\ turns > 0 /\ resumed # "post" /\ resumed' = "post"
  /\ d2SentSinceCut' = IF MUT = "resumeLoses" THEN FALSE ELSE d2SentSinceCut
  /\ prevD2' = d2SentSinceCut /\ lastAct' = "resumePost"
  /\ UNCHANGED <<ps, row, its, th, recorded, bnd, fresh, cutAll, curMode, inPrompt, lastSend, turns,
                 compacts, rawReturns, everBlocked, forked, f6>>

\* ruling 9: a verbatim fork child starts from the parent's items and copies the latch
ForkSplice ==
  /\ FORK /\ ~forked /\ ~inPrompt /\ turns > 0 /\ forked' = TRUE
  /\ its' = [i \in 1..Len(its) |-> [its[i] EXCEPT !.inh = TRUE]]
  /\ th' = [j \in 1..Len(th) |-> [th[j] EXCEPT !.inh = TRUE,
                                   !.cut = IF MUT = "freshChild" THEN FALSE ELSE @,
                                   !.orph = @ \/ ORPHAN]]
  /\ d2SentSinceCut' = IF MUT = "freshChild" THEN FALSE ELSE d2SentSinceCut
  /\ bnd' = IF MUT = "freshChild" THEN Len(its) ELSE bnd
  /\ prevD2' = d2SentSinceCut /\ lastAct' = "fork"
  /\ UNCHANGED <<ps, row, recorded, fresh, cutAll, curMode, inPrompt, lastSend, turns, compacts,
                 rawReturns, everBlocked, resumed, f6>>

\* ruling 10: compaction commits; clear iff no D2-sent Discovery stays installed
Compact ==
  /\ ~inPrompt /\ compacts < 2 /\ (Len(its) > 0 \/ Len(th) > 0)
  /\ \E rel \in BOOLEAN :
     LET ki == IF rel THEN SelectSeq(its, LAMBDA x : DSC) ELSE SelectSeq(its, LAMBDA x : x.inh \/ DSC)
         kt == IF rel THEN << >> ELSE SelectSeq(th, LAMBDA x : x.inh)
         d2Left == \E i \in 1..Len(ki) : ki[i].wasD2
     IN /\ its' = ki /\ th' = kt /\ cutAll' = (kt = << >>)
        /\ d2SentSinceCut' = CASE MUT = "noClear" -> d2SentSinceCut
                              [] MUT = "clearIgnoresPrefix" -> FALSE
                              [] OTHER -> d2SentSinceCut /\ d2Left
        /\ bnd' = IF LATCHSRC = "boundary" THEN Len(ki) ELSE 0
        /\ f6' = IF forked /\ d2Left THEN "compacted" ELSE IF rel THEN "no" ELSE f6
  /\ fresh' = TRUE /\ compacts' = compacts + 1 /\ prevD2' = d2SentSinceCut /\ lastAct' = "compact"
  /\ UNCHANGED <<ps, row, recorded, curMode, inPrompt, lastSend, turns, rawReturns, everBlocked,
                 forked, resumed>>

Next == Turn \/ Continue \/ EndPrompt \/ Switch \/ ResumePre \/ ResumePost \/ ForkSplice \/ Compact
Spec == Init /\ [][Next]_vars

\* ---- kp-u4 brief invariants -------------------------------------------------
NoRawReplayWhileLatched == ~(lastAct = "send" /\ lastSend.latched /\ \E i \in Idx : lastSend.f[i] = "raw")
\* ruling 10 form: the flag goes TRUE -> FALSE only at a compaction commit, and only when
\* no D2-sent Discovery stays installed
LatchClearsOnlyAtCompaction == (prevD2 /\ ~d2SentSinceCut) => (lastAct = "compact" /\ ~D2Installed)
ResumeRestoresLatch ==
  /\ (lastAct = "resumePre" => (d2SentSinceCut = (Len(its) > 0)))
  /\ (lastAct = "resumePost" => d2SentSinceCut = prevD2)
\* d2 -> raw only on the first request after a full cut; raw -> d2 only with every block
\* after the first flipped item cut (ruling 8 item 2)
NoFlipExceptAfterCompaction == /\ (lastSend.d2raw => lastSend.exempt)
                               /\ ~lastSend.rawd2Uncut
\* ant F3 strict (both directions, no cut allowance); expected to fail under every option
NoFlipStrict == (lastSend.d2raw \/ lastSend.rawd2) => lastSend.exempt
NoSigBreak == ~lastSend.sigBad
NoMixedSend == ~(lastSend.mode = "Selected" /\ (\E i \in Idx : lastSend.f[i] = "raw")
                                             /\ (\E i \in Idx : lastSend.f[i] = "d2"))
NoD2UnderSelected == ~(lastSend.mode = "Selected" /\ \E i \in Idx : lastSend.f[i] = "d2")
NoRawOnInactive == ~(lastSend.mode = "Inactive" /\ \E i \in Idx : lastSend.f[i] = "raw")
F2Safe == NoMixedSend /\ NoD2UnderSelected /\ NoRawOnInactive
MB_NoWireStaged == TRUE   \* no refusal arm on perRow; see NativePlayback for the real check
\* ---- ruling 13 against the ruling-8 cut -----------------------------------
\* production-relative: every replayed block has the predecessor it had when produced
ThinkingContiguous == ~lastSend.gap
\* literal reading: no omitted block between two replayed ones
ThinkingContiguousLiteral == ~lastSend.litGap
NoDropInOpenTurn == ~lastSend.openCut
\* f3: T1 (own search raw-sent, now D2) is never sent split
NoRawSentSplit == ~lastSend.rawSplit
\* RETIRED by apex ruling 14 (harness-lab swarm/native-playback/HANDOFF-apex-harness.md:279-324
\* @d9d937d): orphan (owner-None) reasoning may replay. kept for the record, run only as
\* FL_latch_orphan__NoOrphanReplay (expected violated). replaced by
\* CipherSwitch!NoForeignCiphertextAfterProjectedSwitch.
NoOrphanReplay == ~lastSend.orphanSent
\* ---- brief tests as reachability witnesses (expected VIOLATED) ------------
\* f1: latch blocks a turn that would be Selected, then a compaction, then Selected
W_f1 == ~(everBlocked /\ compacts > 0 /\ lastSend.mode = "Selected" /\ lastAct = "send")
\* f2: resumed pre-port session ... Selected only after a compaction
W_f2 == ~(resumed = "pre" /\ lastSend.mode = "Selected" /\ lastAct = "send")
F2Test == (resumed = "pre" /\ compacts = 0 /\ lastAct = "send") => lastSend.mode = "Inactive"
\* f3: a raw -> D2 flip with a cut happens
W_f3 == ~(lastSend.rawd2 /\ \E j \in 1..Len(th) : th[j].cut)
\* f5 (r9): fork child of a latched parent
W_f5 == ~(forked /\ lastAct = "send" /\ lastSend.latched)
\* f6 (r10): fork child compacts with D2-sent inherited discovery, next turn still latched
F6Test == (f6 = "sent") => lastSend.mode = "Inactive"
W_f6 == f6 # "sent"
W_RawReturn == rawReturns = 0
W_Orphan == ~(\E j \in 1..Len(th) : th[j].orph)
W_Continue == ~(lastAct = "send" /\ inPrompt /\ turns > 1 /\ curMode = lastSend.mode)
=============================================================================
