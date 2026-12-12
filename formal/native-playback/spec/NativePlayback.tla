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
(*   (conversation.rs:320, tool_search.rs:526-530; jsonl/mod.rs:724).       *)
(* Switch (@55cc75b0, hosted-search merge 30564358): the persisted switch   *)
(*   projection DROPS the foreign hosted tool-search family from stored     *)
(*   history as ForeignHostedToolSearch (projection.rs:306-316, family      *)
(*   rule :360-371; persisted by actor/mutations.rs:1628-1662). Messages    *)
(*   target drops Call/Output, Responses target drops server kinds, Chat    *)
(*   Completions keeps both. Keyed on the target only, as in the code.      *)
(* Form latch (ruling 8 / 8.1, kp-u4): once an Inactive primary request     *)
(*   carries any Discovery item the session stays Inactive until its first  *)
(*   compaction that leaves no Discovery (set turn.rs:3684-3698, read       *)
(*   switch_projection.rs:887-891, cleared compaction.rs:3463-3478). A      *)
(*   resume carries the persisted latch (RESUME = "carry"); RESUME =        *)
(*   "pull" is the code gap @55cc75b0: remote pull writes no latch          *)
(*   (remote/pull.rs:175@55cc75b0; C2: :189) and resolve_initial re-derives it from Discovery  *)
(*   presence (spawn.rs:1547-1551, persistence.rs:1327-1341). FormLatch.tla *)
(*   owns the latch's own properties; here it only gates re-entry.          *)
(* Pull vs LocalResume (v5): a pull rebuilds chat_history.jsonl from        *)
(*   updates.jsonl alone (remote/pull.rs:105 -> storage/mod.rs:288; the      *)
(*   reducer has no discovery-bearing arm, :266-287 doc), so a pulled copy  *)
(*   has hist = {}; a local resume keeps chat_history, so it keeps          *)
(*   Discovery and restores the summary latch (a pre-port summary or a      *)
(*   re-pull over a local Discovery cache, which the A-26 guard refuses to  *)
(*   overwrite :349-370, derives it from hist, persistence.rs:1327-1341).   *)
(*   PULLSRC = "fork": the pulled session is a fork child whose backend     *)
(*   registration carries no latch (fork.rs:175-191@55cc75b0); the local fork copy   *)
(*   carries it (jsonl/copy.rs:596), so only the pull of a fork loses it.   *)
(*   "forkCarry" = after EL's C3b the fork registration carries the source   *)
(*   latch, so a fork pull carries it like an ordinary session pull.         *)
(* Kinds (tool_search.rs:253-268):                                          *)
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

CONSTANTS MODE, CUT, HISTMODEL, INACTIVE_PROJECT, COMPACT_DROPS_CLI, MaxTurns, SIDEARM, RESUME, COMPACT_RELEASE, PULLSRC, DERIVE,
          STORE, DERIVE_PERSIST, LEGACY_OWES, OVERLATCH
ASSUME MODE \in {"constInactive", "constSelected", "perRow"}
ASSUME CUT \in {"leave", "rewrite", "refuse", "demote"}
ASSUME HISTMODEL \in {"split", "whole"}
ASSUME INACTIVE_PROJECT \in BOOLEAN /\ COMPACT_DROPS_CLI \in BOOLEAN /\ COMPACT_RELEASE \in BOOLEAN
\* SIDEARM (side-call arm, apex ruling 6 @f34b2ac:109-126, EL kp-port-b, PR #28 gate 7b):
\*   "off"       no side calls (all pre-7b cfgs; state counts unchanged)
\*   "r2"        prepare_side_call pins has_searchable=false -> Inactive (side_call.rs:227-235);
\*               a Selected entry gets neutral text (side_call.rs:138-149), never refused
\*   "r2live"    defensive arm exercised: the side call is handed the main turn's mode
\*   "f8live"    mutant: f8d726aa's Selected refusal (side_call.rs:139-143@f8d726aa) on a live entry
\*   "rawMut"    mutant: a Selected side call sends server-kind discovery raw
ASSUME SIDEARM \in {"off", "r2", "r2live", "f8live", "rawMut"}
\* RESUME: "carry" = a resume restores the persisted latch (ruling 8.1, the fixed behaviour);
\*   "pull" = negative control for the no-latch resume gap (remote/pull.rs:175@55cc75b0 -> spawn.rs:1547-1551; pre-C2)
ASSUME RESUME \in {"carry", "pull"}
\* PULLSRC: "session" = Pull of an ordinary session (latch from the pulled metadata: carried under RESUME = "carry");
\*   "fork" = Pull of a fork child registered by fork.rs:175-191@55cc75b0, whose ExportedMetadata has no latch (pre-C3b mutant pin)
\*   "forkCarry" = the same pull after EL's C3b: fork_export_metadata (fork.rs:170-196) carries the source latch (v5.1; code shape at 22b443bb)
ASSUME PULLSRC \in {"session", "fork", "forkCarry"}
\* DERIVE: LocalResume may derive the latch from hist (pre-port summary, or a re-pull over a local Discovery cache)
ASSUME DERIVE \in BOOLEAN
\* STORE (v6): "explicit" (v7: the normal shape) = `stored` tracks what summary.json / the remote session actually hold:
\*   "ok" = Some(live latch) written by the writers (turn.rs:3711-3713 on a set, compaction.rs:3481-3483 on a clear, each via
\*   persist_native_form_latch -> PersistenceMsg::NativeFormLatch, persistence.rs:2594-2601; and, at C3c, the load_light
\*   write-through, persistence.rs:3547-3562), "none" = a pre-port summary with no latch.
\*   "live" = the v5 shape (the persisted/pushed latch always equals the live latch, `stored` stays "ok"); kept as NP_live_*.
\* DERIVE_PERSIST: does a LocalResume derive (stored None, latch derived from Discovery, resolve_initial persistence.rs:1327-1341)
\*   write the derived latch through? TRUE = C3c (load_light stores it in the summary before init_remote_sync and sends
\*   PersistenceMsg::NativeFormLatch, persistence.rs:3547-3562; v7 normal shape); FALSE = pre-C3c code at 22b443bb
\*   (resolve_initial is pure, the derived latch only filled the actor mutex, spawn.rs:1583): the mutant pin.
ASSUME STORE \in {"live", "explicit"}
ASSUME DERIVE_PERSIST \in BOOLEAN
\* LEGACY_OWES (v7): a legacy session (stored None) that already holds Discovery is owed the latch that the first load_light derive
\*   would give it (resolve_initial None arm, persistence.rs:1327-1341). With LEGACY_OWES, a Pull of such a session before any
\*   LocalResume ran drops the owed latch: the ghost latchedSinceCut is set at the Pull, so the loss is a violation. This is the known
\*   post-C3c residual (HL, v7): a fork copies a None source latch (copy.rs:596-601) and registers it as None (fork.rs:175-194), so a
\*   pull before the child's first load_light reaches Selected; the same holds for any unopened legacy session. FALSE for every cfg
\*   except NP_neg_forkLegacyUnopened{,_demote}.
ASSUME LEGACY_OWES \in BOOLEAN
\* OVERLATCH (v8, PROVISIONAL @726a9b94, ruling R-8.1a): only the live session authors the latch; a dormant writer carries the
\*   remote latch verbatim (remote/latch_carry.rs:27-54), so the remote may hold a stale Some(true) the live session no longer
\*   holds (stored = "over"). A Pull adopts it (pull.rs:157-168). R-8.1a says over-latching costs only W_NoForcedInactive;
\*   NP_over_* checks every NP property with it on. FALSE in every other cfg (state counts unchanged).
ASSUME OVERLATCH \in BOOLEAN

Backends == {"msgs", "resp", "cc"}
Rows == [b : Backends, sst : BOOLEAN]
Kinds == {"srv", "srvBad", "cli", "minted"}
Outs == {"none", "ok", "refused_wire_staged", "refused_plan", "refused_cutover"}
NoSend == [raw |-> FALSE, d2 |-> FALSE, bad |-> FALSE, rawInactive |-> FALSE]

VARIABLES row, lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered,
          srvEnc, flipped, turns, side, latched, latchedSinceCut, forced, escaped,
          latchedEver, cutSinceLatch, released, stored
vars == <<row, lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side,
          latched, latchedSinceCut, forced, escaped, latchedEver, cutSinceLatch, released, stored>>
\* ghosts (ruling 8.1): latchedSinceCut = a latch was set and no compaction has cleared it since
\*   (a no-latch Pull does NOT clear it); forced = this turn's Selected vote was forced Inactive
\*   by the latch; escaped = some turn ran Selected while latchedSinceCut held.
\* ghosts (pr75 v4): latchedEver = a latch was ever set; cutSinceLatch = a compaction ran after the
\*   latest latch set; released = a turn ran Selected with latchedEver /\ cutSinceLatch.
NoSide == [n |-> 0, entry |-> "none", out |-> "none", tsItem |-> FALSE, d2 |-> FALSE, hadDisc |-> FALSE]

TypeOK ==
  /\ row \in Rows /\ lastB \in Backends \cup {"none"} /\ hist \subseteq Kinds
  /\ lastMode \in {"none", "Inactive", "Selected"} /\ lastOut \in Outs
  /\ send \in [raw : BOOLEAN, d2 : BOOLEAN, bad : BOOLEAN, rawInactive : BOOLEAN]
  /\ {demoted, everDemoted, reentered, flipped} \subseteq BOOLEAN
  /\ srvEnc \in {"none", "raw", "d2"} /\ turns \in 0..MaxTurns
  /\ {latched, latchedSinceCut, forced, escaped, latchedEver, cutSinceLatch, released} \subseteq BOOLEAN
  /\ stored \in {"ok", "none", "over"}

Init ==
  /\ row \in Rows /\ lastB = "none" /\ hist = {} /\ lastMode = "none" /\ lastOut = "none" /\ send = NoSend
  /\ demoted = FALSE /\ everDemoted = FALSE /\ reentered = FALSE
  /\ srvEnc = "none" /\ flipped = FALSE /\ turns = 0 /\ side = NoSide
  /\ latched = FALSE /\ latchedSinceCut = FALSE /\ forced = FALSE /\ escaped = FALSE
  /\ latchedEver = FALSE /\ cutSinceLatch = FALSE /\ released = FALSE
  /\ stored \in (IF STORE = "explicit" THEN {"ok", "none"} ELSE {"ok"})

Selector(r, searchable) ==
  CASE MODE = "constInactive" -> "Inactive"
    [] MODE = "constSelected" -> "Selected"
    [] OTHER -> IF r.b = "msgs" /\ r.sst /\ searchable THEN "Selected" ELSE "Inactive"

Blocking(h) == h \cap {"cli", "srvBad"} # {}
\* apex's demote predicate is one more selector input; the form latch wins first
\* (settle_native_mode returns Inactive before reading history, switch_projection.rs:887-891)
ModeOf(r, searchable, h) ==
  IF Selector(r, searchable) = "Selected" /\ latched THEN "Inactive"
  ELSE IF CUT = "demote" /\ Selector(r, searchable) = "Selected" /\ Blocking(h)
    THEN "Inactive" ELSE Selector(r, searchable)

EncodeSel(h) == [raw |-> h \cap {"srv", "minted"} # {}, d2 |-> "cli" \in h,
                 bad |-> "srvBad" \in h, rawInactive |-> FALSE]
EncodeInact(h) == [raw |-> FALSE, d2 |-> h # {}, bad |-> FALSE,
                   rawInactive |-> (h \cap {"srv", "minted"} # {}) /\ ~INACTIVE_PROJECT]

\* the kind a search in this turn writes
Written(md, r, k) == IF HISTMODEL = "whole" /\ md = "Inactive" THEN "cli" ELSE k

\* a model switch persists the projection of stored history for the target row (projection.rs:306-316)
Foreign(b) == CASE b = "msgs" -> {"cli"} [] b = "resp" -> {"srv", "srvBad", "minted"} [] OTHER -> {}
Switch ==
  /\ \E r \in Rows : r # row /\ row' = r /\ hist' = hist \ Foreign(r.b)
  /\ UNCHANGED <<lastB, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side,
                 latched, latchedSinceCut, forced, escaped, latchedEver, cutSinceLatch, released, stored>>

\* compaction (F10). Two arms:
\*   partial (COMPACT_DROPS_CLI): drops client-kind items only (open: hs-u4 keeps hosted items)
\*   release (COMPACT_RELEASE, pr75 v4): an idle compaction installs summary-only history. The primary
\*     path builds from state_context.for_compaction() (compaction.rs:2978), whose recent_messages is
\*     empty (xai-chat-state compaction_utils.rs:906), and re-appends only LIVE pending Discovery groups
\*     (retain_live_pending_discovery_items, compaction.rs:1680-1716, 3044-3045), which do not exist
\*     between model turns. So no Discovery survives and the latch clears (compaction.rs:3131 ->
\*     3463-3478). Enabled whenever there is Discovery or a latch; manual /compact runs at any idle point.
CompactCommit(h) ==
  /\ hist' = h
  /\ latched' = (latched /\ h # {})      \* clears only when no Discovery survives (compaction.rs:3463-3478)
  /\ latchedSinceCut' = latched'          \* a compaction is the only cut
  /\ cutSinceLatch' = latchedEver
  /\ stored' = IF latched' # latched THEN "ok" ELSE stored   \* a clear is persisted and pushed (compaction.rs:3481-3483)
  /\ UNCHANGED <<row, lastB, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side,
                 forced, escaped, latchedEver, released>>
Compact ==
  \/ COMPACT_DROPS_CLI /\ "cli" \in hist /\ CompactCommit(hist \ {"cli"})
  \/ COMPACT_RELEASE /\ (hist # {} \/ latched) /\ CompactCommit({})

\* Pull (remote/pull.rs:105 -> storage/mod.rs:288): history is rebuilt from updates only, which emits zero
\* discovery rows, so hist = {}. The latch comes from the pulled summary: "carry" = C2 behaviour (carried even
\* with hist = {}), otherwise (pre-C2) write_summary wrote None (pull.rs:175@55cc75b0; C2 parses the remote latch, pull.rs:157-163/:189) and resolve_initial finds no Discovery.
\* A fork child's backend registration has no latch at 55cc75b0 (fork.rs:175-191; C3b: fork_export_metadata, fork.rs:170-196), so PULLSRC = "fork" never carries it
\* (model of pre-C3b code). With C3b the registration carries the source latch: PULLSRC = "forkCarry" carries it under
\* RESUME = "carry", the same as an ordinary session pull.
\* The ghosts are NOT touched: the pulled copy is the same (or the inheriting, ruling 9) session.
Pull ==
  LET carried == RESUME = "carry" /\ PULLSRC \in {"session", "forkCarry"} /\ stored \in {"ok", "over"} IN
  /\ hist' = {}
  /\ latched' = IF carried THEN (latched \/ stored = "over") ELSE FALSE
  \* explicit store: the pulled summary holds the remote latch only if the remote had one ("ok"); otherwise None
  /\ stored' = IF STORE = "live" THEN stored ELSE IF carried THEN "ok" ELSE "none"
  \* v8 OVERLATCH: adopting a stale-true remote latch is a latch set from here on (owed until a cut); only reachable via "over"
  /\ latchedSinceCut' = (latchedSinceCut \/ (LEGACY_OWES /\ stored = "none" /\ hist # {} /\ ~latched) \/ (latched' /\ ~latched))
  /\ latchedEver' = (latchedEver \/ latched')
  /\ cutSinceLatch' = (cutSinceLatch /\ ~(latched' /\ ~latched))
  /\ UNCHANGED <<row, lastB, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side,
                 forced, escaped, released>>

\* LocalResume: chat_history is kept, so hist is unchanged. The summary latch is restored (a stutter); with DERIVE
\* a summary with no latch (pre-port, or re-pull over a local Discovery cache) derives it from hist
\* (persistence.rs:1327-1341): latched iff Discovery present. A session that already latched and has hist = {}
\* cannot have a latch-less summary (every post-port write carries it), so the derive arm needs hist # {}.
\* STORE = "explicit": stored "ok" restores the saved latch verbatim (Some(saved) => saved); stored "none" re-derives it from the
\* loaded history (resolve_initial None arm), in memory only unless DERIVE_PERSIST.
LocalResume ==
  /\ hist' = hist
  /\ IF STORE = "live"
       THEN /\ \/ latched' = latched
               \/ DERIVE /\ hist # {} /\ latched' = TRUE
            /\ stored' = stored
       \* "over" is a remote-only value: the local summary still holds the live latch
       ELSE /\ latched' = IF stored \in {"ok", "over"} THEN latched ELSE hist # {}
            \* load_light stores and pushes a derived latch only when it is set (`.filter(d2_sent_since_cut)`), so a derive over no Discovery leaves None
            /\ stored' = IF stored = "none" /\ DERIVE_PERSIST /\ hist # {} THEN "ok" ELSE stored
  /\ latchedSinceCut' = (latchedSinceCut \/ latched')
  /\ latchedEver' = (latchedEver \/ latched')
  /\ cutSinceLatch' = (cutSinceLatch /\ ~(latched' /\ ~latched))
  /\ UNCHANGED <<row, lastB, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side,
                 forced, escaped, released>>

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
  \* an Inactive request carrying any Discovery latches the session (turn.rs:3684-3698)
  /\ latched' = (latched \/ (md = "Inactive" /\ hist # {}))
  /\ stored' = IF latched' # latched THEN "ok" ELSE stored   \* a set is persisted and pushed (turn.rs:3711-3713)
  /\ latchedSinceCut' = (latchedSinceCut \/ latched')
  /\ forced' = (sel = "Selected" /\ latched)
  /\ escaped' = (escaped \/ (md = "Selected" /\ latchedSinceCut))
  /\ latchedEver' = (latchedEver \/ latched')
  /\ cutSinceLatch' = (cutSinceLatch /\ ~(latched' /\ ~latched))
  /\ released' = (released \/ (md = "Selected" /\ latchedEver /\ cutSinceLatch))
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
                 srvEnc, flipped, turns, latched, latchedSinceCut, forced, escaped,
                 latchedEver, cutSinceLatch, released, stored>>

\* v8 OVERLATCH: a dormant writer carries a stale-true remote latch verbatim while the live latch is clear. It stays until the
\* next live latch write (over-approximation: the code's next flush would already repair it)
OverLatch ==
  /\ OVERLATCH /\ STORE = "explicit" /\ ~latched /\ stored' = "over"
  /\ UNCHANGED <<row, lastB, hist, lastMode, lastOut, send, demoted, everDemoted, reentered, srvEnc, flipped, turns, side,
                 latched, latchedSinceCut, forced, escaped, latchedEver, cutSinceLatch, released>>

Next == Turn \/ Switch \/ Compact \/ SideCall \/ Pull \/ LocalResume \/ OverLatch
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
\* ruling 8.1 safety: no Selected turn while a latch is set with no compaction since
LatchHoldsUntilCut == ~escaped
\* a latch set with no compaction since is still set: only Compact clears it (compaction.rs:3463-3478)
NoSilentLatchLoss == latchedSinceCut => latched
\* reachability: a latch outlives its Discovery (a carried latch after Pull, or a switch drop); only Compact may then clear it
W_NoLatchedEmptyHist == ~(latched /\ hist = {})
\* Selected again after a demote, or Selected while latched since the last cut (8.1: only after a compaction)
\* WITNESS, not a gate on carry shapes: LatchHoldsUntilCut is the 8.1 safety property. V on every perRow CUT that
\* compacts (the legitimate post-cut release); P only where nothing compacts.
W_NoReentry == ~reentered /\ LatchHoldsUntilCut
\* a Selected vote forced Inactive by the form latch (turn.rs:3684-3698, switch_projection.rs:887-891);
\* fires under every CUT policy, it is real code behaviour
W_NoForcedInactive == ~forced
\* reachability (ruling 8.1 release): Selected after a latch was set and a compaction ran since
W_NoReleaseAfterCut == ~released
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
