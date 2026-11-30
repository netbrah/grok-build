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

CONSTANTS MODE, CUT, HISTMODEL, INACTIVE_PROJECT, COMPACT_DROPS_CLI, MaxTurns
ASSUME MODE \in {"constInactive", "constSelected", "perRow"}
ASSUME CUT \in {"leave", "rewrite", "refuse", "demote"}
ASSUME HISTMODEL \in {"split", "whole"}
ASSUME INACTIVE_PROJECT \in BOOLEAN /\ COMPACT_DROPS_CLI \in BOOLEAN

Backends == {"msgs", "resp", "cc"}
Rows == [b : Backends, sst : BOOLEAN]
Kinds == {"srv", "srvBad", "cli", "minted"}
Outs == {"none", "ok", "refused_wire_staged", "refused_plan", "refused_cutover"}
NoSend == [raw |-> FALSE, d2 |-> FALSE, bad |-> FALSE, rawInactive |-> FALSE]

VARIABLES row, lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered,
          srvEnc, flipped, turns
vars == <<row, lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns>>

TypeOK ==
  /\ row \in Rows /\ lastB \in Backends \cup {"none"} /\ hist \subseteq Kinds
  /\ lastMode \in {"none", "Inactive", "Selected"} /\ lastOut \in Outs
  /\ send \in [raw : BOOLEAN, d2 : BOOLEAN, bad : BOOLEAN, rawInactive : BOOLEAN]
  /\ {demoted, everDemoted, reentered, flipped} \subseteq BOOLEAN
  /\ srvEnc \in {"none", "raw", "d2"} /\ turns \in 0..MaxTurns

Init ==
  /\ row \in Rows /\ lastB = "none" /\ hist = {} /\ lastMode = "none" /\ lastOut = "none" /\ send = NoSend
  /\ demoted = FALSE /\ everDemoted = FALSE /\ reentered = FALSE
  /\ srvEnc = "none" /\ flipped = FALSE /\ turns = 0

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
  /\ UNCHANGED <<lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns>>

\* compaction (F10) drops client-kind items only if it does (open: hs-u4 keeps hosted items)
Compact ==
  /\ COMPACT_DROPS_CLI /\ "cli" \in hist /\ hist' = hist \ {"cli"}
  /\ UNCHANGED <<row, lastB, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns>>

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
  /\ turns < MaxTurns /\ turns' = turns + 1 /\ lastMode' = md /\ lastB' = row.b /\ UNCHANGED row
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

Next == Turn \/ Switch \/ Compact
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
=============================================================================
