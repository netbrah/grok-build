------------------------- MODULE HostedCompactSwitch -------------------------
(* hs-u4: hosted items through F10 compaction and through a wire switch.    *)
(* Spec: HOSTED-SEARCH-BRIEF-r1.md Unit 4 (grok-plans@4f9a73d7 :34), brief  *)
(* hs-u4-compact.md; job-owner answers FORMAL-ANSWERS.md §5-6@b0a45ae6.    *)
(*                                                                          *)
(* Wires: "R" = Responses row, tool_search = "server" (tool_search_call /   *)
(* tool_search_output, null call_id, paired by order); "M" = Messages row,  *)
(* tool_search = "server" (server_tool_use / tool_search_tool_result,       *)
(* paired by id). Both directions are live at f8d726a:                      *)
(*   M-hosted items are stored as Discovery in every native-history mode:   *)
(*     xai-grok-sampler/src/stream/messages.rs:827-855@f8d726a              *)
(*   the Codex splice copies raw() for every Discovery kind:                *)
(*     xai-grok-sampling-types/src/conversation.rs:2856-2864@f8d726a        *)
(*   projection is a persisted rewrite of stored history:                   *)
(*     xai-chat-state/src/actor/mutations.rs:770-808@f8d726a                 *)
(*   precedent (Gemini code execution, keep iff backend matches):           *)
(*     conversation/projection.rs:276-287@f8d726a                            *)
(*   no Discovery arm yet: projection.rs:46,56-57@f8d726a ("today_no_arm")  *)
(*                                                                          *)
(* Compaction, two modes (FORMAL-ANSWERS.md §6):                            *)
(*   local  summary of a prefix; the cut never splits a group (call..output,*)
(*          tool_use..result, fc..fco); the tail is kept verbatim           *)
(*          (xai-chat-state/src/compaction_utils.rs:592,687@f8d726a;        *)
(*           tool_search.rs:7602-7628@f8d726a).                             *)
(*   remote Codex v2: the whole history is sent; the result is the genuine  *)
(*          user tail plus one compaction item                              *)
(*          (compaction_utils.rs:1484-1505@f8d726a). Only on R.             *)
(* "Survive" = a hosted item leaves history only by a recorded projection   *)
(* drop; otherwise it is still in history or the compactor was sent it.     *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MaxTurns, MaxSwitch, MaxCompact, MUTANT

Mutants == {"none",
            "compact_drops_hosted",   \* compactor request + tail filter hosted items
            "cut_anywhere",           \* local cut may split a group
            "project_one_direction",  \* only R->M projects; M-hosted reach R
            "project_m_to_r_only",    \* only M->R projects; R-hosted reach M
            "project_half_pair",      \* projection drops the call half only
            "project_drops_call_keeps_output", \* also drops the loaded fc, keeps fco
            "remote_keeps_hosted",    \* remote result keeps raw hosted items
            "today_no_arm"}           \* no Discovery arm: nothing projected (f8d726a)
ASSUME MUTANT \in Mutants

RHosted == {"tsc", "tso"}
MHosted == {"stu", "tstr"}
Hosted  == RHosted \cup MHosted
Origin(k) == IF k \in RHosted THEN "R" ELSE IF k \in MHosted THEN "M" ELSE "-"

\* id = 10*turn + position (ghost, for survival accounting); grp = turn of the group
Item(k, cid, ns, id) == [k |-> k, cid |-> cid, ns |-> ns, id |-> id]

VARIABLES hist, wire, turn, nsw, ncomp, sent, sentWire, born, mborn, gone, seen, preRemote
vars == <<hist, wire, turn, nsw, ncomp, sent, sentWire, born, mborn, gone, seen, preRemote>>

Init ==
  /\ hist = << >>
  /\ wire \in {"R", "M"}
  /\ turn = 0
  /\ nsw = 0
  /\ ncomp = 0
  /\ sent = << >>
  /\ sentWire = "none"
  /\ born = {}       \* hosted ids ever produced
  /\ mborn = {}      \* of those, Messages-minted
  /\ gone = {}       \* hosted ids removed by a recorded projection drop
  /\ seen = {}       \* ids the compactor was sent
  /\ preRemote = {}  \* hosted ids that existed at a remote compaction

Ids(s) == {s[i].id : i \in 1..Len(s)}
HostedIds(s) == {s[i].id : i \in {j \in 1..Len(s) : s[j].k \in Hosted}}
Filter(s, P(_)) == SelectSeq(s, P)

\* ---- turns ---------------------------------------------------------------
\* R search: user, tsc, tso, fc(namespace), fco, msg     (brief :19)
\* R search_inj: user, tsc, inj, tso, fc, fco, msg       (F-1 history)
\* M search: user, stu, tstr, fc, fco, msg               (Messages server search)
TurnItems(w, s, t) ==
  LET b == 10 * t IN
  CASE s = "text" -> << Item("user", 0, FALSE, b+1), Item("msg", 0, FALSE, b+2) >>
    [] s = "search" /\ w = "R" ->
         << Item("user", 0, FALSE, b+1), Item("tsc", 0, FALSE, b+2), Item("tso", 0, FALSE, b+3),
            Item("fc", t, TRUE, b+4), Item("fco", t, FALSE, b+5), Item("msg", 0, FALSE, b+6) >>
    [] s = "search_inj" /\ w = "R" ->
         << Item("user", 0, FALSE, b+1), Item("tsc", 0, FALSE, b+2), Item("inj", 0, FALSE, b+7),
            Item("tso", 0, FALSE, b+3), Item("fc", t, TRUE, b+4), Item("fco", t, FALSE, b+5),
            Item("msg", 0, FALSE, b+6) >>
    [] OTHER ->
         << Item("user", 0, FALSE, b+1), Item("stu", t, FALSE, b+2), Item("tstr", t, FALSE, b+3),
            Item("fc", t, FALSE, b+4), Item("fco", t, FALSE, b+5), Item("msg", 0, FALSE, b+6) >>

Turn(s) ==
  /\ turn < MaxTurns
  /\ ~(s = "search_inj" /\ wire = "M")
  /\ turn' = turn + 1
  /\ sent' = hist
  /\ sentWire' = wire
  /\ hist' = hist \o TurnItems(wire, s, turn + 1)
  /\ born' = born \cup HostedIds(TurnItems(wire, s, turn + 1))
  /\ mborn' = IF wire = "M" THEN mborn \cup HostedIds(TurnItems(wire, s, turn + 1)) ELSE mborn
  /\ UNCHANGED <<wire, nsw, ncomp, gone, seen, preRemote>>

\* ---- switch-time projection (projection.rs) ------------------------------
Foreign(it, target) == it.k \in Hosted /\ Origin(it.k) # target

DropOnSwitch(it, target) ==
  CASE MUTANT = "today_no_arm"          -> FALSE
    [] MUTANT = "project_one_direction" -> Foreign(it, target) /\ target = "M"
    [] MUTANT = "project_m_to_r_only"   -> Foreign(it, target) /\ target = "R"
    [] MUTANT = "project_half_pair"     -> Foreign(it, target) /\ it.k \in {"tsc", "stu"}
    [] OTHER                            -> Foreign(it, target)

DropsFc(it, h, target) ==
  /\ MUTANT = "project_drops_call_keeps_output"
  /\ it.k = "fc"
  /\ \E i \in 1..Len(h) : Foreign(h[i], target) /\ h[i].id \div 10 = it.id \div 10

Project(h, target) == Filter(h, LAMBDA it : ~DropOnSwitch(it, target) /\ ~DropsFc(it, h, target))
Other(w) == IF w = "R" THEN "M" ELSE "R"

Switch ==
  /\ nsw < MaxSwitch
  /\ nsw' = nsw + 1
  /\ wire' = Other(wire)
  /\ hist' = Project(hist, Other(wire))
  /\ gone' = gone \cup (HostedIds(hist) \ HostedIds(Project(hist, Other(wire))))
  /\ UNCHANGED <<turn, ncomp, sent, sentWire, born, mborn, seen, preRemote>>

\* ---- compaction (F10) ----------------------------------------------------
\* groups: items sharing a turn that are a hosted pair or an fc/fco pair
InGroup(it) == it.k \in Hosted \cup {"fc", "fco", "inj"}
\* a local cut after position c splits a group iff some group member is on
\* each side (an injected row between the halves belongs to the group).
Splits(h, c) == \E i \in 1..c, j \in (c+1)..Len(h) :
                  InGroup(h[i]) /\ InGroup(h[j]) /\ h[i].id \div 10 = h[j].id \div 10
CutPoints(h) ==
  IF MUTANT = "cut_anywhere" THEN 1..Len(h)
  ELSE {c \in 1..Len(h) : ~Splits(h, c)}

CompactKeep(it) == ~(MUTANT = "compact_drops_hosted" /\ it.k \in Hosted)

CompactLocal ==
  /\ ncomp < MaxCompact
  /\ Len(hist) > 0
  /\ \E c \in CutPoints(hist) :
       LET pre  == SubSeq(hist, 1, c)
           tail == SubSeq(hist, c + 1, Len(hist))
       IN /\ seen' = seen \cup Ids(Filter(pre, CompactKeep))
          /\ hist' = << Item("sum", 0, FALSE, 0) >> \o Filter(tail, CompactKeep)
  /\ ncomp' = ncomp + 1
  /\ UNCHANGED <<wire, turn, nsw, sent, sentWire, born, mborn, gone, preRemote>>

\* Codex remote v2: whole history in the request; result = user tail + item.
RemoteKeep(it) == it.k = "user" \/ (MUTANT = "remote_keeps_hosted" /\ it.k \in Hosted)
CompactRemote ==
  /\ wire = "R"
  /\ ncomp < MaxCompact
  /\ Len(hist) > 0
  /\ seen' = seen \cup Ids(Filter(hist, CompactKeep))
  /\ preRemote' = preRemote \cup HostedIds(hist)
  /\ hist' = Filter(hist, RemoteKeep) \o << Item("cmp", 0, FALSE, 0) >>
  /\ ncomp' = ncomp + 1
  /\ UNCHANGED <<wire, turn, nsw, sent, sentWire, born, mborn, gone>>

SendNow ==
  /\ sent' = hist
  /\ sentWire' = wire
  /\ UNCHANGED <<hist, wire, turn, nsw, ncomp, born, mborn, gone, seen, preRemote>>

Next == (\E s \in {"text", "search", "search_inj"} : Turn(s)) \/ Switch
        \/ CompactLocal \/ CompactRemote \/ SendNow
Spec == Init /\ [][Next]_vars

\* ---- invariants -------------------------------------------------------------
\* U4-a no request carries a hosted item minted by another wire (brief :34)
NoMixedSend == \A i \in 1..Len(sent) : sent[i].k \in Hosted => Origin(sent[i].k) = sentWire

\* U4-b hosted items survive F10 compaction (brief :34; FORMAL-ANSWERS §6)
SurvivesCompaction == \A id \in born : id \in Ids(hist) \/ id \in gone \/ id \in seen

\* U4-b' remote v2: no hosted item from before the compaction stays raw after it
NoRawAfterRemote == Ids(hist) \cap preRemote = {}

\* U4-c pairing through projection and compaction (order pairing for R)
CountK(s, n, k) == Cardinality({i \in 1..n : s[i].k = k})
RPairs(s) ==
  /\ \A n \in 1..Len(s) : CountK(s, n, "tso") <= CountK(s, n, "tsc")
  /\ CountK(s, Len(s), "tso") = CountK(s, Len(s), "tsc")
MPairs(s) ==
  /\ \A i \in 1..Len(s) : s[i].k = "stu" => \E j \in (i+1)..Len(s) : s[j].k = "tstr" /\ s[j].cid = s[i].cid
  /\ \A j \in 1..Len(s) : s[j].k = "tstr" => \E i \in 1..(j-1) : s[i].k = "stu" /\ s[i].cid = s[j].cid
FPairs(s) ==
  /\ \A i \in 1..Len(s) : s[i].k = "fc" => \E j \in (i+1)..Len(s) : s[j].k = "fco" /\ s[j].cid = s[i].cid
  /\ \A j \in 1..Len(s) : s[j].k = "fco" => \E i \in 1..(j-1) : s[i].k = "fc" /\ s[i].cid = s[j].cid
PairingKept == RPairs(hist) /\ MPairs(hist) /\ FPairs(hist) /\ RPairs(sent) /\ MPairs(sent) /\ FPairs(sent)

\* R->M->R leaves a namespaced fc whose loading output was projected away.
\* First-party accepts that shape (HANDOFF-oai-harness-u2u4.md:36-47@b3f06f4:
\* namespace kept, search items gone, 200 for top-level and member, n=1 each),
\* so there is no invariant here; the witness shows the state is reached.
UnbackedNamespacedSend ==
  sentWire = "R" /\
  \E i \in 1..Len(sent) : sent[i].k = "fc" /\ sent[i].ns /\
     ~\E j \in 1..(i-1) : sent[j].k \in {"tso", "sum", "cmp"}

\* ---- witnesses: expected VIOLATED on MUTANT = "none" ----------------------
W_NoSwitchOverHosted == ~(nsw >= 1 /\ gone # {})
W_NoUnbackedNamespacedSend == ~UnbackedNamespacedSend
\* M->R direction: an M-hosted item is dropped on a switch to R
W_NoMtoRDrop == ~(wire = "R" /\ gone \cap mborn # {})
W_NoCompactOverHosted == ~(ncomp >= 1 /\ seen \cap born # {})
W_NoHostedTailAfterCompact == ~(ncomp >= 1 /\ \E i \in 1..Len(hist) : hist[i].k \in Hosted /\ hist[i].id \notin preRemote /\
                                 \E j \in 1..(i-1) : hist[j].k = "sum")
W_NoRemoteCompact == ~(preRemote # {})
W_NoInjectedSplitAvoided == ~(ncomp >= 1 /\ \E i \in 1..Len(hist) : hist[i].k = "inj")
W_NoHostedSendBothWires ==
  ~(\E i \in 1..Len(sent) : sent[i].k \in Hosted /\ sentWire = "R" /\ nsw >= 1 /\ Origin(sent[i].k) = "R")
=============================================================================
