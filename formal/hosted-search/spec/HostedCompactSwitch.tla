------------------------- MODULE HostedCompactSwitch -------------------------
(* hs-u4: hosted items through F10 compaction and through a wire switch.    *)
(* Spec: HOSTED-SEARCH-BRIEF-r1.md Unit 4 (grok-plans@4f9a73d7 :34), brief  *)
(* hs-u4-compact.md (harness-lab).                                          *)
(*                                                                          *)
(* Wires: "R" = a Responses row with tool_search = "server" (hosted        *)
(* tool_search_call / tool_search_output, null call_id, positional pair);   *)
(* "M" = a Messages row with tool_search = "server" (Anthropic              *)
(* server_tool_use / tool_search_tool_result, paired by id). "Both          *)
(* directions" is read as R->M drops R-hosted items and M->R drops          *)
(* M-hosted items ("the same way other hosted items are", brief :34).       *)
(*                                                                          *)
(* Code facts at f8d726aa (base of feat/hosted-tool-search):                *)
(*   projection is a persisted, destructive rewrite of stored history:      *)
(*     xai-chat-state/src/actor/mutations.rs:770-808@f8d726a                 *)
(*   precedent arm (Gemini code execution): keep iff target backend matches,*)
(*     else drop with a recorded reason:                                     *)
(*     xai-grok-sampling-types/src/conversation/projection.rs:276-287@f8d726a*)
(*   no Discovery arm yet; the catch-all clones it:                          *)
(*     projection.rs:46,56-57@f8d726a (mutant "today_no_arm")                *)
(*                                                                          *)
(* Compaction (F10, 160f4a26) is modelled as: the compactor is sent a       *)
(* prefix of history (cut only at a user-turn boundary), the prefix is      *)
(* replaced by one summary item that records which items it saw, and the   *)
(* tail is kept verbatim. "Survive" is read as: no hosted item of the       *)
(* current wire vanishes except by projection; it is either still in        *)
(* history or was seen by the compactor.                                     *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MaxTurns, MaxSwitch, MaxCompact, MUTANT

Mutants == {"none",
            "compact_drops_hosted",   \* compactor request + tail filter hosted items
            "cut_anywhere",           \* compaction cut may split a group
            "project_one_direction",  \* only R->M projects; M-hosted reach R
            "project_half_pair",      \* projection drops the call half only
            "project_drops_call_keeps_output", \* also drops the fc after the pair, keeps fco
            "today_no_arm"}           \* no Discovery arm: nothing projected (f8d726a)
ASSUME MUTANT \in Mutants

RHosted == {"tsc", "tso"}
MHosted == {"stu", "tstr"}
Hosted  == RHosted \cup MHosted
Origin(k) == IF k \in RHosted THEN "R" ELSE IF k \in MHosted THEN "M" ELSE "-"

\* id is unique per item: 10*turn + position (ghost, for survival accounting)
Item(k, cid, ns, id) == [k |-> k, cid |-> cid, ns |-> ns, id |-> id]

VARIABLES hist, wire, turn, nsw, ncomp, sent, sentWire, born, gone, seen
vars == <<hist, wire, turn, nsw, ncomp, sent, sentWire, born, gone, seen>>

Init ==
  /\ hist = << >>
  /\ wire \in {"R", "M"}
  /\ turn = 0
  /\ nsw = 0
  /\ ncomp = 0
  /\ sent = << >>
  /\ sentWire = "none"
  /\ born = {}      \* ids of hosted items ever produced
  /\ gone = {}      \* ids removed by projection (recorded drops)
  /\ seen = {}      \* ids the compactor was sent

Ids(s) == {s[i].id : i \in 1..Len(s)}
HostedIds(s) == {s[i].id : i \in {j \in 1..Len(s) : s[j].k \in Hosted}}

Filter(s, P(_)) == SelectSeq(s, P)

\* ---- turns ---------------------------------------------------------------
\* R search: user, tsc, tso, fc(namespace), fco, msg   (brief :19)
\* M search: user, stu, tstr, fc, fco, msg             (Messages server search)
TurnItems(w, s, t) ==
  LET b == 10 * t IN
  IF s = "text" THEN << Item("user", 0, FALSE, b+1), Item("msg", 0, FALSE, b+2) >>
  ELSE IF w = "R"
  THEN << Item("user", 0, FALSE, b+1), Item("tsc", 0, FALSE, b+2), Item("tso", 0, FALSE, b+3),
          Item("fc", t, TRUE, b+4), Item("fco", t, FALSE, b+5), Item("msg", 0, FALSE, b+6) >>
  ELSE << Item("user", 0, FALSE, b+1), Item("stu", t, FALSE, b+2), Item("tstr", t, FALSE, b+3),
          Item("fc", t, FALSE, b+4), Item("fco", t, FALSE, b+5), Item("msg", 0, FALSE, b+6) >>

\* Send then ingest, as one step: the request is the history as it stands.
Turn(s) ==
  /\ turn < MaxTurns
  /\ turn' = turn + 1
  /\ sent' = hist
  /\ sentWire' = wire
  /\ hist' = hist \o TurnItems(wire, s, turn + 1)
  /\ born' = born \cup HostedIds(TurnItems(wire, s, turn + 1))
  /\ UNCHANGED <<wire, nsw, ncomp, gone, seen>>

\* ---- switch-time projection (projection.rs) ------------------------------
Foreign(it, target) == it.k \in Hosted /\ Origin(it.k) # target

DropOnSwitch(it, target) ==
  CASE MUTANT = "today_no_arm"          -> FALSE
    [] MUTANT = "project_one_direction" -> Foreign(it, target) /\ target = "M"
    [] MUTANT = "project_half_pair"     -> Foreign(it, target) /\ it.k \in {"tsc", "stu"}
    [] OTHER                            -> Foreign(it, target)

\* the project_drops_call_keeps_output mutant also drops the fc that the
\* dropped discovery loaded (cid matched by turn), keeping its fco.
DropsFc(it, h, target) ==
  /\ MUTANT = "project_drops_call_keeps_output"
  /\ it.k = "fc"
  /\ \E i \in 1..Len(h) : Foreign(h[i], target) /\ h[i].id \div 10 = it.id \div 10

Project(h, target) == Filter(h, LAMBDA it : ~DropOnSwitch(it, target) /\ ~DropsFc(it, h, target))

Switch ==
  /\ nsw < MaxSwitch
  /\ nsw' = nsw + 1
  /\ wire' = IF wire = "R" THEN "M" ELSE "R"
  /\ hist' = Project(hist, IF wire = "R" THEN "M" ELSE "R")
  /\ gone' = gone \cup (HostedIds(hist) \ HostedIds(Project(hist, IF wire = "R" THEN "M" ELSE "R")))
  /\ UNCHANGED <<turn, ncomp, sent, sentWire, born, seen>>

\* ---- compaction (F10) ----------------------------------------------------
CutPoints(h) ==
  IF MUTANT = "cut_anywhere" THEN 1..Len(h)
  ELSE {c \in 1..Len(h) : c = Len(h) \/ h[c+1].k = "user"}

CompactKeep(it) == ~(MUTANT = "compact_drops_hosted" /\ it.k \in Hosted)

Compact ==
  /\ ncomp < MaxCompact
  /\ Len(hist) > 0
  /\ \E c \in CutPoints(hist) :
       LET pre  == SubSeq(hist, 1, c)
           tail == SubSeq(hist, c + 1, Len(hist))
           req  == Filter(pre, CompactKeep)
       IN /\ seen' = seen \cup Ids(req)
          /\ hist' = << Item("sum", 0, FALSE, 0) >> \o Filter(tail, CompactKeep)
  /\ ncomp' = ncomp + 1
  /\ UNCHANGED <<wire, turn, nsw, sent, sentWire, born, gone>>

\* a final request on the current wire, so the last state is checked too
SendNow ==
  /\ sent' = hist
  /\ sentWire' = wire
  /\ UNCHANGED <<hist, wire, turn, nsw, ncomp, born, gone, seen>>

Next == (\E s \in {"text", "search"} : Turn(s)) \/ Switch \/ Compact \/ SendNow
Spec == Init /\ [][Next]_vars

\* ---- invariants: each one is a brief clause --------------------------------
\* U4-a "project them away on a wire switch" (brief :34): no request carries
\* a hosted item minted by another wire.
NoMixedSend == \A i \in 1..Len(sent) : sent[i].k \in Hosted => Origin(sent[i].k) = sentWire

\* U4-b "hosted items must survive F10's compaction path" (brief :34): a
\* hosted item disappears only by a recorded projection drop; otherwise it
\* is still in history or the compactor saw it.
SurvivesCompaction == \A id \in born : id \in Ids(hist) \/ id \in gone \/ id \in seen

\* U4-c "keep pairing intact" through projection and compaction (brief :33-34)
RPairs(s) ==
  /\ \A i \in 1..Len(s) : s[i].k = "tsc" => i < Len(s) /\ s[i+1].k = "tso"
  /\ \A i \in 1..Len(s) : s[i].k = "tso" => i > 1 /\ s[i-1].k = "tsc"
MPairs(s) ==
  /\ \A i \in 1..Len(s) : s[i].k = "stu" => \E j \in (i+1)..Len(s) : s[j].k = "tstr" /\ s[j].cid = s[i].cid
  /\ \A j \in 1..Len(s) : s[j].k = "tstr" => \E i \in 1..(j-1) : s[i].k = "stu" /\ s[i].cid = s[j].cid
FPairs(s) ==
  /\ \A i \in 1..Len(s) : s[i].k = "fc" => \E j \in (i+1)..Len(s) : s[j].k = "fco" /\ s[j].cid = s[i].cid
  /\ \A j \in 1..Len(s) : s[j].k = "fco" => \E i \in 1..(j-1) : s[i].k = "fc" /\ s[i].cid = s[j].cid
PairingKept == RPairs(hist) /\ MPairs(hist) /\ FPairs(hist) /\ RPairs(sent) /\ MPairs(sent) /\ FPairs(sent)

\* OPEN (not a brief clause): on R, a namespaced fc is preceded by the
\* tool_search_output that loaded it. The brief is silent on what happens
\* after R->M->R drops that output; expected VIOLATED, reported as a question.
NamespaceBacked ==
  sentWire = "R" =>
    \A i \in 1..Len(sent) : (sent[i].k = "fc" /\ sent[i].ns) =>
       \/ \E j \in 1..(i-1) : sent[j].k = "tso" /\ sent[j].id \div 10 = sent[i].id \div 10
       \/ \E j \in 1..(i-1) : sent[j].k = "sum"

\* ---- witnesses: expected VIOLATED on MUTANT = "none" ----------------------
W_NoSwitchOverHosted == ~(nsw >= 1 /\ gone # {})
W_NoCompactOverHosted == ~(ncomp >= 1 /\ seen \cap born # {})
W_NoHostedTailAfterCompact ==
  ~(ncomp >= 1 /\ \E i \in 1..Len(hist) : hist[i].k \in Hosted)
W_NoHostedSendBothWires ==
  ~(\E i \in 1..Len(sent) : sent[i].k \in Hosted /\ sentWire = "R" /\ nsw >= 1 /\ Origin(sent[i].k) = "R")
=============================================================================
