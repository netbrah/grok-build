------------------------ MODULE HostedCompactSwitch3W ------------------------
(* 3-wire + neutral-wire extension of grok-build HostedCompactSwitch.tla      *)
(* (origin/feat/native-playback@4c9818a4c) adding ApiBackend::Interactions    *)
(* ("I") alongside Responses ("R"), Messages ("M"), and neutral ("N" =        *)
(* ChatCompletions / GenerateContent) plus backend-scoped server tools:       *)
(*   - "gce" = BackendToolKind::GeminiCodeExecution (GenerateContent only)    *)
(*   - "ist" = BackendToolKind::GeminiInteractionsServerTool (Interactions)   *)
(*                                                                            *)
(* Shape B (distinct Interactions discovery kinds):                           *)
(*   RHosted == {"tsc", "tso"}        (Call / Output)                         *)
(*   MHosted == {"stu", "tstr"}       (ServerToolUse / ToolSearchToolResult)  *)
(*   IHosted == {"icall", "iout"}     (InteractionsCall / InteractionsOutput) *)
(*   Neutral wire "N" (CC / GC) owns no hosted discovery family and keeps all *)
(*   three so R->N->R and I->N->I stay lossless, while I->N->M drops IHosted  *)
(*   upon entering M.                                                         *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MaxTurns, MaxSwitch, MaxCompact, MUTANT

Mutants == {
  "none",
  "shape_a_reuse_call_kind",  \* Shape A hazard: I mints tsc/tso -> raw leak to R
  "no_i_drop_on_m",           \* forgets to drop IHosted when switching to M
  "no_i_drop_on_r",           \* forgets to drop IHosted when switching to R
  "no_rm_drop_on_i",          \* forgets to drop RHosted/MHosted when switching to I
  "project_half_pair_i",      \* drops icall without iout
  "retain_gce_on_i",          \* relaxes projection.rs:295 to keep GC parts on I
  "retain_ist_on_gc",         \* keeps Interactions server-tool steps on GC
  "cut_anywhere",             \* local compaction may split a discovery/fc group
  "compact_drops_hosted",     \* local compaction drops hosted items without seeing/recording
  "remote_keeps_hosted"       \* remote compaction keeps raw hosted items
}
ASSUME MUTANT \in Mutants

Wires == {"R", "M", "I", "GC", "CC"}
DiscoveryWires == {"R", "M", "I"}

RHosted == {"tsc", "tso"}
MHosted == {"stu", "tstr"}
IHosted == {"icall", "iout"}
Hosted  == RHosted \cup MHosted \cup IHosted
SrvTools == {"gce", "ist"}

Origin(k) ==
  IF k \in RHosted THEN "R"
  ELSE IF k \in MHosted THEN "M"
  ELSE IF k \in IHosted THEN "I"
  ELSE "-"

SrvBackend(k) ==
  IF k = "gce" THEN "GC"
  ELSE IF k = "ist" THEN "I"
  ELSE "-"

Item(k, cid, mintWire, id) == [k |-> k, cid |-> cid, mw |-> mintWire, id |-> id]

VARIABLES hist, wire, turn, nsw, ncomp, sent, sentWire, born, gone, seen, preRemote
vars == <<hist, wire, turn, nsw, ncomp, sent, sentWire, born, gone, seen, preRemote>>

Init ==
  /\ hist = << >>
  /\ wire \in Wires
  /\ turn = 0
  /\ nsw = 0
  /\ ncomp = 0
  /\ sent = << >>
  /\ sentWire = "none"
  /\ born = {}
  /\ gone = {}
  /\ seen = {}
  /\ preRemote = {}

Ids(s) == {s[i].id : i \in 1..Len(s)}
HostedIds(s) == {s[i].id : i \in {j \in 1..Len(s) : s[j].k \in Hosted}}
Filter(s, P(_)) == SelectSeq(s, P)

TurnItems(w, s, t) ==
  LET b == 10 * t IN
  CASE s = "text" -> << Item("user", 0, w, b+1), Item("msg", 0, w, b+2) >>
    [] s = "search" /\ w = "R" ->
         << Item("user", 0, w, b+1), Item("tsc", t, "R", b+2), Item("tso", t, "R", b+3),
            Item("fc", t, "R", b+4), Item("fco", t, "R", b+5), Item("msg", 0, w, b+6) >>
    [] s = "search" /\ w = "M" ->
         << Item("user", 0, w, b+1), Item("stu", t, "M", b+2), Item("tstr", t, "M", b+3),
            Item("fc", t, "M", b+4), Item("fco", t, "M", b+5), Item("msg", 0, w, b+6) >>
    [] s = "search" /\ w = "I" ->
         IF MUTANT = "shape_a_reuse_call_kind" THEN
           << Item("user", 0, w, b+1), Item("tsc", t, "I", b+2), Item("tso", t, "I", b+3),
              Item("fc", t, "I", b+4), Item("fco", t, "I", b+5), Item("msg", 0, w, b+6) >>
         ELSE
           << Item("user", 0, w, b+1), Item("icall", t, "I", b+2), Item("iout", t, "I", b+3),
              Item("fc", t, "I", b+4), Item("fco", t, "I", b+5), Item("msg", 0, w, b+6) >>
    [] s = "srvtool" /\ w = "GC" ->
         << Item("user", 0, w, b+1), Item("gce", t, "GC", b+2), Item("msg", 0, w, b+3) >>
    [] s = "srvtool" /\ w = "I" ->
         << Item("user", 0, w, b+1), Item("ist", t, "I", b+2), Item("msg", 0, w, b+3) >>
    [] OTHER -> << Item("user", 0, w, b+1), Item("msg", 0, w, b+2) >>

Turn(s) ==
  /\ turn < MaxTurns
  /\ (s = "search" => wire \in DiscoveryWires)
  /\ (s = "srvtool" => wire \in {"GC", "I"})
  /\ turn' = turn + 1
  /\ sent' = hist
  /\ sentWire' = wire
  /\ LET items == TurnItems(wire, s, turn + 1)
     IN /\ hist' = hist \o items
        /\ born' = born \cup HostedIds(items)
  /\ UNCHANGED <<wire, nsw, ncomp, gone, seen, preRemote>>

\* ---- Switch-time projection (projection.rs:292-315,360-371) -----------------
\* ForeignHostedToolSearch across 3 discovery wires; CC & GC keep all (D3 stub)
ForeignDisc(it, target) ==
  it.k \in Hosted /\ target \in DiscoveryWires /\ Origin(it.k) # target

DropDisc(it, target) ==
  CASE MUTANT = "no_i_drop_on_m"      -> ForeignDisc(it, target) /\ ~(it.k \in IHosted /\ target = "M")
    [] MUTANT = "no_i_drop_on_r"      -> ForeignDisc(it, target) /\ ~(it.k \in IHosted /\ target = "R")
    [] MUTANT = "no_rm_drop_on_i"     -> ForeignDisc(it, target) /\ target # "I"
    [] MUTANT = "project_half_pair_i" ->
         IF it.k \in IHosted /\ target \in {"R", "M"} THEN it.k = "icall" ELSE ForeignDisc(it, target)
    [] OTHER                          -> ForeignDisc(it, target)

DropSrvTool(it, target) ==
  IF it.k = "gce" THEN
    IF MUTANT = "retain_gce_on_i" THEN target \notin {"GC", "I"} ELSE target # "GC"
  ELSE IF it.k = "ist" THEN
    IF MUTANT = "retain_ist_on_gc" THEN target \notin {"I", "GC"} ELSE target # "I"
  ELSE FALSE

Project(h, target) ==
  Filter(h, LAMBDA it : ~DropDisc(it, target) /\ ~DropSrvTool(it, target))

Switch ==
  /\ nsw < MaxSwitch
  /\ \E target \in Wires \ {wire} :
       LET ph == Project(hist, target)
       IN /\ nsw' = nsw + 1
          /\ wire' = target
          /\ hist' = ph
          /\ gone' = gone \cup (HostedIds(hist) \ HostedIds(ph))
  /\ UNCHANGED <<turn, ncomp, sent, sentWire, born, seen, preRemote>>

\* ---- Compaction (F10) -------------------------------------------------------
InGroup(it) == it.k \in Hosted \cup {"fc", "fco"}
Splits(h, c) ==
  \E i \in 1..c, j \in (c+1)..Len(h) :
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
          /\ hist' = << Item("sum", 0, wire, 0) >> \o Filter(tail, CompactKeep)
  /\ ncomp' = ncomp + 1
  /\ UNCHANGED <<wire, turn, nsw, sent, sentWire, born, gone, preRemote>>

RemoteKeep(it) == it.k = "user" \/ (MUTANT = "remote_keeps_hosted" /\ it.k \in Hosted)

CompactRemote ==
  /\ wire = "R"
  /\ ncomp < MaxCompact
  /\ Len(hist) > 0
  /\ seen' = seen \cup Ids(Filter(hist, CompactKeep))
  /\ preRemote' = preRemote \cup HostedIds(hist)
  /\ hist' = Filter(hist, RemoteKeep) \o << Item("cmp", 0, "R", 0) >>
  /\ ncomp' = ncomp + 1
  /\ UNCHANGED <<wire, turn, nsw, sent, sentWire, born, gone>>

SendNow ==
  /\ sent' = hist
  /\ sentWire' = wire
  /\ UNCHANGED <<hist, wire, turn, nsw, ncomp, born, gone, seen, preRemote>>

Next == (\E s \in {"text", "search", "srvtool"} : Turn(s)) \/ Switch
        \/ CompactLocal \/ CompactRemote \/ SendNow
Spec == Init /\ [][Next]_vars

\* ======================= INVARIANTS ==========================================

\* H1: On any discovery wire {R, M, I}, no request carries a hosted discovery item
\*     minted by another wire (checks BOTH kind origin AND minting wire mw,
\*     catching Shape A raw() bleed across I -> R!).
NoMixedSend ==
  sentWire \in DiscoveryWires =>
    \A i \in 1..Len(sent) : sent[i].k \in Hosted => (Origin(sent[i].k) = sentWire /\ sent[i].mw = sentWire)

\* H2: Backend-scoped server-tool carriers never ride on a foreign backend
NoForeignServerTool ==
  sentWire # "none" =>
    \A i \in 1..Len(sent) : sent[i].k \in SrvTools => SrvBackend(sent[i].k) = sentWire

\* H3: Hosted discovery items survive F10 compaction (in hist, recorded gone, or seen by compactor)
SurvivesCompaction ==
  \A id \in born : id \in Ids(hist) \/ id \in gone \/ id \in seen

\* H4: Remote compaction leaves no pre-compaction raw hosted items
NoRawAfterRemote ==
  Ids(hist) \cap preRemote = {}

\* H5: Pair-atomicity across R, M, I discovery pairs and fc/fco pairs
PairsByCid(s, kcall, kout) ==
  /\ \A i \in 1..Len(s) : s[i].k = kcall => \E j \in (i+1)..Len(s) : s[j].k = kout /\ s[j].cid = s[i].cid
  /\ \A j \in 1..Len(s) : s[j].k = kout  => \E i \in 1..(j-1) : s[i].k = kcall /\ s[i].cid = s[j].cid

AllPairs(s) ==
  /\ PairsByCid(s, "tsc", "tso")
  /\ PairsByCid(s, "stu", "tstr")
  /\ PairsByCid(s, "icall", "iout")
  /\ PairsByCid(s, "fc", "fco")

PairingKept == AllPairs(hist) /\ AllPairs(sent)

AllSafe == NoMixedSend /\ NoForeignServerTool /\ SurvivesCompaction /\ NoRawAfterRemote /\ PairingKept

\* ======================= WITNESSES (expected V on MUTANT="none") =============
\* I -> CC -> I keeps Interactions discovery lossless across neutral hop
W_NoNeutralRoundtripI == ~(sentWire = "I" /\ nsw >= 2 /\ \E i \in 1..Len(sent) : sent[i].k = "icall")
\* I -> M drops Interactions discovery
W_NoItoMDrop == ~(wire = "M" /\ gone # {})
\* GC -> I drops GenerateContent GeminiCodeExecution
W_NoGcToISwitch == ~(wire = "I" /\ nsw >= 1 /\ \E i \in 1..Len(hist) : hist[i].k = "ist")
===============================================================================
