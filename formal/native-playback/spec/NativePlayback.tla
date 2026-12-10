---------------------------- MODULE NativePlayback ----------------------------
(* Session-level native-history mode, the 11-25 wire-staged refusal, and    *)
(* the F2 cutover, split by Discovery item KIND, across turns, model        *)
(* switches and compaction. One Turn = one primary turn that either refuses *)
(* before HTTP or sends one request. Code facts cite @5b1fcd2d unless noted.*)
(* MODE (switch_projection.rs selector):                                    *)
(*   "constInactive" base f8d726aa: PRODUCTION_NATIVE_HISTORY_MODE=Inactive *)
(*                   switch_projection.rs:152-153,163-169@f8d726aa          *)
(*   "constSelected" k5-s6 ecdf54ad (11-25): constant Selected,             *)
(*                   switch_projection.rs:160-161@ecdf54ad; finalize refuses*)
(*                   non-Messages, turn.rs:4920-4925@ecdf54ad               *)
(*   "perRow"        5b1fcd2d: constant removed by 4771c9f1; Selected iff   *)
(*                   Messages /\ sst /\ has_searchable_tools,               *)
(*                   switch_projection.rs:227-246; read once turn.rs:2990-  *)
(*                   3011; wire_staged arm gone (turn.rs:5032-5070)         *)
(* History is persisted NEUTRAL: Discovery{item} serialises item.raw        *)
(*   (conversation.rs:320, tool_search.rs:526-530; jsonl/mod.rs:724), the   *)
(*   switch projection does not touch Discovery (projection.rs:180-191,     *)
(*   257-306). Kinds (tool_search.rs:253-268):                              *)
(*   "srv"    ServerToolUse/ToolSearchToolResult whose raw round-trips      *)
(*   "srvBad" server kind whose raw does not round-trip (messages.rs:       *)
(*            1368-1383 -> ContentBlock::Unknown, the encoder refusal gate) *)
(*   "cli"    Call/Output (Responses family, client or hosted)              *)
(*   "minted" a cli item rewritten to server kind with an invented id       *)
(* Encode (messages.rs:1357-1460): Selected emits srv raw (:1361-1385);     *)
(*   everything else is D2-materialised tool_use/tool_result (:1394-1460).  *)
(*   Inactive = all D2. D2 closes the assistant message before the result   *)
(*   (:1481) - the thinking split is an encode artifact, not persisted.     *)
(* HISTMODEL "whole" reproduces the old ReplayCutover.tla assumption (every *)
(*   Inactive-written item is converted on disk); "split" is the code.      *)
(* CUT (F2 policy; apex ruled demote @1e74f81; all modelled):               *)
(*   leave | rewrite | refuse (turn-level) | demote (selector input:        *)
(*   Selected needs no cli/srvBad in retained history)                      *)
(* constSelected Messages /\ sst: 11-25 saw InvalidDeclarations on turn 1   *)
(*   (grok-plans ledger.md:31136@4f9a73d); mechanism NOT transcribed, the   *)
(*   model only ALLOWS it (planRef).                                        *)
EXTENDS Naturals

CONSTANTS MODE, CUT, HISTMODEL, INACTIVE_PROJECT, COMPACT_DROPS_CLI, MaxTurns, SIDEARM
ASSUME MODE \in {"constInactive", "constSelected", "perRow"}
ASSUME CUT \in {"leave", "rewrite", "refuse", "demote"}
ASSUME HISTMODEL \in {"split", "whole"}
ASSUME INACTIVE_PROJECT \in BOOLEAN /\ COMPACT_DROPS_CLI \in BOOLEAN
\* SIDEARM (side-call arm, apex ruling 6 @f34b2ac:109-126, EL kp-port-b, PR #28 gate 7b):
\*   "off"       no side calls (all pre-7b cfgs; state counts unchanged)
\*   "r2"        prepare_side_call pins has_searchable=false -> Inactive (side_call.rs:227-235);
\*               a Selected entry gets neutral text (side_call.rs:138-149), never refused
\*   "r2live"    defensive arm exercised: the side call is handed the main turn's mode
\*   "f8live"    mutant: f8d726aa's Selected refusal (side_call.rs:139-143@f8d726aa) on a live entry
\*   "rawMut"    mutant: a Selected side call sends server-kind discovery raw
ASSUME SIDEARM \in {"off", "r2", "r2live", "f8live", "rawMut"}

Backends == {"msgs", "resp", "cc"}
Rows == [b : Backends, sst : BOOLEAN]
Kinds == {"srv", "srvBad", "cli", "minted"}
Outs == {"none", "ok", "refused_wire_staged", "refused_plan", "refused_cutover"}
NoSend == [raw |-> FALSE, d2 |-> FALSE, bad |-> FALSE, rawInactive |-> FALSE]

VARIABLES row, lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered,
          srvEnc, flipped, turns, side
vars == <<row, lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side>>
NoSide == [n |-> 0, entry |-> "none", out |-> "none", tsItem |-> FALSE, d2 |-> FALSE, hadDisc |-> FALSE]

TypeOK ==
  /\ row \in Rows /\ lastB \in Backends \cup {"none"} /\ hist \subseteq Kinds
  /\ lastMode \in {"none", "Inactive", "Selected"} /\ lastOut \in Outs
  /\ send \in [raw : BOOLEAN, d2 : BOOLEAN, bad : BOOLEAN, rawInactive : BOOLEAN]
  /\ {demoted, everDemoted, reentered, flipped} \subseteq BOOLEAN
  /\ srvEnc \in {"none", "raw", "d2"} /\ turns \in 0..MaxTurns

Init ==
  /\ row \in Rows /\ lastB = "none" /\ hist = {} /\ lastMode = "none" /\ lastOut = "none" /\ send = NoSend
  /\ demoted = FALSE /\ everDemoted = FALSE /\ reentered = FALSE
  /\ srvEnc = "none" /\ flipped = FALSE /\ turns = 0 /\ side = NoSide

Selector(r, searchable) ==
  CASE MODE = "constInactive" -> "Inactive"
    [] MODE = "constSelected" -> "Selected"
    [] OTHER -> IF r.b = "msgs" /\ r.sst /\ searchable THEN "Selected" ELSE "Inactive"

Blocking(h) == h \cap {"cli", "srvBad"} # {}
\* apex's demote predicate is one more selector input
ModeOf(r, searchable, h) ==
  IF CUT = "demote" /\ Selector(r, searchable) = "Selected" /\ Blocking(h)
    THEN "Inactive" ELSE Selector(r, searchable)

EncodeSel(h) == [raw |-> h \cap {"srv", "minted"} # {}, d2 |-> "cli" \in h,
                 bad |-> "srvBad" \in h, rawInactive |-> FALSE]
EncodeInact(h) == [raw |-> FALSE, d2 |-> h # {}, bad |-> FALSE,
                   rawInactive |-> (h \cap {"srv", "minted"} # {}) /\ ~INACTIVE_PROJECT]

\* the kind a search in this turn writes
Written(md, r, k) == IF HISTMODEL = "whole" /\ md = "Inactive" THEN "cli" ELSE k

Switch ==
  /\ \E r \in Rows : r # row /\ row' = r
  /\ UNCHANGED <<lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side>>

\* compaction (F10) drops client-kind items only if it does (open: hs-u4 keeps hosted items)
Compact ==
  /\ COMPACT_DROPS_CLI /\ "cli" \in hist /\ hist' = hist \ {"cli"}
  /\ UNCHANGED <<row, lastB, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side>>

TurnWith(searchable, searched, bad, planRef) ==
  LET sel == Selector(row, searchable)
      md  == ModeOf(row, searchable, hist)
      adm == row.sst /\ searchable
      dem == sel = "Selected" /\ md = "Inactive"
      \* a Discovery item is written only by an admitted tool_search (declared iff admitted):
      \* Messages -> server kind, Responses -> client kind (tool_search_call/output).
      \* An un-admitted row searches through the bridge search_tool: a plain ToolCall, not Discovery.
      k   == IF row.b = "msgs" THEN (IF bad THEN "srvBad" ELSE "srv") ELSE "cli"
      grow == IF searched /\ adm /\ row.b \in {"msgs", "resp"} THEN {Written(md, row, k)} ELSE {}
      enc == IF md = "Selected" THEN EncodeSel(hist) ELSE EncodeInact(hist)
      senc == IF "srv" \notin hist THEN srvEnc ELSE IF md = "Selected" THEN "raw" ELSE "d2"
  IN
  /\ turns < MaxTurns /\ turns' = turns + 1 /\ lastMode' = md /\ lastB' = row.b /\ UNCHANGED <<row, side>>
  /\ demoted' = dem /\ everDemoted' = (everDemoted \/ dem)
  /\ IF md = "Selected" /\ MODE = "constSelected" /\ row.b # "msgs"
       THEN /\ lastOut' = "refused_wire_staged" /\ send' = NoSend
            /\ UNCHANGED <<hist, reentered, srvEnc, flipped>>
     ELSE IF md = "Selected" /\ MODE = "constSelected" /\ row.sst /\ planRef
       THEN /\ lastOut' = "refused_plan" /\ send' = NoSend
            /\ UNCHANGED <<hist, reentered, srvEnc, flipped>>
     ELSE IF md = "Selected" /\ CUT = "refuse" /\ Blocking(hist)
       THEN /\ lastOut' = "refused_cutover" /\ send' = NoSend
            /\ UNCHANGED <<hist, reentered, srvEnc, flipped>>
     ELSE IF md = "Selected" /\ CUT = "rewrite" /\ "cli" \in hist
       THEN /\ lastOut' = "ok"
            /\ hist' = ((hist \ {"cli"}) \cup {"minted"}) \cup grow
            /\ send' = EncodeSel((hist \ {"cli"}) \cup {"minted"})
            /\ reentered' = (reentered \/ everDemoted) /\ srvEnc' = senc
            /\ flipped' = (flipped \/ (srvEnc # "none" /\ senc # srvEnc))
     ELSE /\ lastOut' = "ok" /\ send' = enc /\ hist' = hist \cup grow
          /\ reentered' = (reentered \/ (everDemoted /\ md = "Selected"))
          /\ srvEnc' = senc /\ flipped' = (flipped \/ (srvEnc # "none" /\ senc # srvEnc))

Turn == \E searchable, searched, bad, planRef \in BOOLEAN : TurnWith(searchable, searched, bad, planRef)

\* a side call (btw / recap / turn summary) between main turns. It never writes the main
\* history (ruling 6 check 5: persistence_tx side records only), so hist is UNCHANGED.
\* Encoders: no native_history/preparation on the side request (side_call.rs:173-195), so the raw
\* arm (messages.rs:1361-1385) cannot run; Inactive = D2/text (:1386-1460); Responses/CC send
\* Discovery as text (responses.rs:768, chat_completions.rs:185).
SideCall ==
  /\ SIDEARM # "off" /\ side.n < 2 /\ turns > 0
  /\ LET entry == IF SIDEARM = "r2" THEN Selector(row, FALSE)
                  ELSE IF lastMode = "none" THEN "Inactive" ELSE lastMode
         disc == hist \cap {"srv", "srvBad", "cli", "minted"} # {}
         o == IF entry = "Selected" /\ SIDEARM = "f8live" THEN "refused" ELSE "ok"
         ts == o = "ok" /\ entry = "Selected" /\ SIDEARM = "rawMut" /\ row.b = "msgs"
               /\ hist \cap {"srv", "minted"} # {}
     IN side' = [n |-> side.n + 1, entry |-> entry, out |-> o, tsItem |-> ts,
                 d2 |-> (o = "ok" /\ entry = "Inactive" /\ disc), hadDisc |-> disc]
  /\ UNCHANGED <<row, lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered,
                 srvEnc, flipped, turns>>

Next == Turn \/ Switch \/ Compact \/ SideCall
Spec == Init /\ [][Next]_vars

\* ---- switch_projection / 11-25 -----------------------------------------------
MB_NoWireStaged == lastOut # "refused_wire_staged"            \* merge-blocking for kp-u5
SelectedOnlyMessages == lastMode = "Selected" => lastB = "msgs"
ProdInactive == lastMode # "Selected"                        \* EL's literal "stays Inactive"
\* ---- F2 (ReplayCutover invariant 4, split by kind) ----------------------------
NoMixedSend == ~(lastMode = "Selected" /\ send.raw /\ send.d2)
NoD2UnderSelected == ~(lastMode = "Selected" /\ send.d2)
NoInvalidRaw == ~(lastMode = "Selected" /\ send.bad)
NoInventedId == "minted" \notin hist
NoRawOnInactive == ~send.rawInactive
NoCutoverRefusal == lastOut # "refused_cutover"
F2Safe == NoMixedSend /\ NoD2UnderSelected /\ NoInvalidRaw /\ NoInventedId /\ NoRawOnInactive
\* ---- witnesses (expected VIOLATED where noted) ---------------------------------
W_NoDemote == ~demoted                      \* demote fires
W_NoSelectedRaw == ~(lastMode = "Selected" /\ send.raw)   \* raw replay of srv history happens
W_NoReentry == ~reentered                   \* Selected again after a demote
W_NoFlip == ~flipped                        \* the same srv items sent D2 in one turn, raw in another
W_NoCliHist == "cli" \notin hist
\* ---- side calls (PR #28 gate 7b) ------------------------------------------------
\* no tool-search ITEM (server_tool_use / tool_search_tool_result / tool_search_call /
\* tool_search_output) on a side-call wire. Declarations (bm25 entry, defer_loading) are
\* NOT items and do reach an admitted side call (ruling 6 check 3); not modelled.
NoToolSearchOnSideCallWire == ~side.tsItem
NoSideCallRefusal == side.out # "refused"
W_NoSideCall == side.n = 0
W_NoSideWithDisc == ~(side.out = "ok" /\ side.hadDisc)
W_NoSelectedSideEntry == side.entry # "Selected"
=============================================================================
