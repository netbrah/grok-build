----------------------- MODULE InteractionsPlaybackSite -----------------------
(* Verifies NativePlayback + SiteAgreement / SiteAgreementU3 + R23Turn        *)
(* invariants when ApiBackend::Interactions ("inter") is added with           *)
(* ToolSearchMode::Client and NativeHistoryRequirement::Inactive.             *)
(*                                                                            *)
(* Covers:                                                                    *)
(*   - Interactions stays Inactive (production_native_replay_domain = None,   *)
(*     switch_projection.rs:510; row_native_history_eligible = FALSE, :723)   *)
(*   - Interactions discovery ("i_cli" = InteractionsCall/InteractionsOutput) *)
(*     is dropped as ForeignHostedToolSearch on projected switch to Messages  *)
(*     (projection.rs:306-315,360-371) AND triggers demote_selected_for_      *)
(*     client_discovery via has_non_raw_messages_discovery (messages.rs:1089) *)
(*     if it ever survives into an unprojected Messages turn                  *)
(*   - Inactive Interactions primary turn carrying Discovery latches          *)
(*     d2_sent_since_cut until compaction clears with zero surviving Discovery*)
(*   - Withholding search_tool/use_tool bridge on admitted Interactions       *)
(*     primary (sampler_turn.rs:687-691) AND auxiliary side calls             *)
(*     (side_call.rs:267) preserves SiteAgreement / SiteAgreementU3 /         *)
(*     R23Turn AND enforces NoDualSearchAd + SideCallPrefixParity.            *)
EXTENDS Naturals, FiniteSets

CONSTANTS MUT, MaxTurns

Mutants == {
  "none",
  "interactions_votes_selected",
  "no_demote_on_i_disc",
  "no_latch_on_i_disc",
  "no_bridge_withhold_i_primary",
  "no_bridge_withhold_i_sidecall",
  "sidecall_forces_selected"
}
ASSUME MUT \in Mutants /\ MaxTurns \in 1..4

Backends == {"msgs", "resp", "inter", "cc", "gc"}
Rows == [b : Backends, sst : BOOLEAN]
DiscKinds == {"srv", "r_cli", "i_cli"}

VARIABLES
  row, hist, latched, turns,
  stored, m3, reqAdm, rewrite, out,
  primaryBridgeWithheld, sideBridgeWithheld,
  primaryNativeDecl, sideNativeDecl,
  sentRaw, sentD2, lastKind, lastB, sentWithDisc

vars == <<row, hist, latched, turns,
          stored, m3, reqAdm, rewrite, out,
          primaryBridgeWithheld, sideBridgeWithheld,
          primaryNativeDecl, sideNativeDecl,
          sentRaw, sentD2, lastKind, lastB, sentWithDisc>>

VoteSelected(r, hasSearchable) ==
  IF MUT = "interactions_votes_selected" /\ r.b = "inter" /\ r.sst /\ hasSearchable THEN TRUE
  ELSE r.b = "msgs" /\ r.sst /\ hasSearchable

HasNonRawMessagesDisc(h) ==
  IF MUT = "no_demote_on_i_disc" THEN ("r_cli" \in h)
  ELSE ("r_cli" \in h \/ "i_cli" \in h)

SettleMode(r, hasSearchable, h, isLatched) ==
  IF ~VoteSelected(r, hasSearchable) THEN "Inactive"
  ELSE IF isLatched THEN "Inactive"
  ELSE IF HasNonRawMessagesDisc(h) THEN "Inactive"
  ELSE "Selected"

ProjectHist(h, targetB) ==
  CASE targetB = "msgs"  -> h \ {"r_cli", "i_cli"}
    [] targetB = "resp"  -> h \ {"srv", "i_cli"}
    [] targetB = "inter" -> h \ {"srv", "r_cli"}
    [] OTHER             -> h

WithholdsPrimaryBridge(b, adm) ==
  IF ~adm THEN FALSE
  ELSE IF b = "inter" THEN (MUT # "no_bridge_withhold_i_primary")
  ELSE b \in {"resp", "msgs"}

WithholdsSideBridge(b, adm) ==
  IF ~adm THEN FALSE
  ELSE IF b = "inter" THEN (MUT # "no_bridge_withhold_i_sidecall")
  ELSE b = "resp"

EmitsNativeSearchDecl(b, adm) ==
  adm /\ b \in {"msgs", "resp", "inter"}

Init ==
  /\ row \in Rows
  /\ hist = {}
  /\ latched = FALSE
  /\ turns = 0
  /\ stored = "none"
  /\ m3 = "none"
  /\ reqAdm = FALSE
  /\ rewrite = FALSE
  /\ out = "none"
  /\ primaryBridgeWithheld = FALSE
  /\ sideBridgeWithheld = FALSE
  /\ primaryNativeDecl = FALSE
  /\ sideNativeDecl = FALSE
  /\ sentRaw = FALSE
  /\ sentD2 = FALSE
  /\ lastKind = "none"
  /\ lastB = "none"
  /\ sentWithDisc = FALSE

Switch ==
  /\ turns < MaxTurns
  /\ \E nr \in Rows, projected \in BOOLEAN :
       /\ nr # row
       /\ row' = nr
       /\ hist' = IF projected THEN ProjectHist(hist, nr.b) ELSE hist
  /\ UNCHANGED <<latched, turns, stored, m3, reqAdm, rewrite, out,
                 primaryBridgeWithheld, sideBridgeWithheld,
                 primaryNativeDecl, sideNativeDecl,
                 sentRaw, sentD2, lastKind, lastB, sentWithDisc>>

Compact ==
  /\ turns < MaxTurns
  /\ (hist # {} \/ latched)
  /\ \E keepDisc \in BOOLEAN :
       /\ hist' = IF keepDisc THEN hist ELSE {}
       /\ latched' = (latched /\ hist' # {})
       /\ sentWithDisc' = FALSE
  /\ UNCHANGED <<row, turns, stored, m3, reqAdm, rewrite, out,
                 primaryBridgeWithheld, sideBridgeWithheld,
                 primaryNativeDecl, sideNativeDecl,
                 sentRaw, sentD2, lastKind, lastB>>

PrimaryTurn ==
  /\ turns < MaxTurns
  /\ \E hasSearchable, searched \in BOOLEAN :
       LET adm  == row.sst /\ hasSearchable
           st   == SettleMode(row, hasSearchable, hist, latched)
           s3   == st
           keep == adm /\ row.b \in {"msgs", "resp"}
           rw   == (s3 = "Selected" /\ ~keep /\ hist # {})
           raw  == (st = "Selected" /\ row.b = "msgs" /\ "srv" \in hist)
           d2   == (row.b = "msgs" /\
                     (("r_cli" \in hist) \/ ("i_cli" \in hist) \/ ("srv" \in hist /\ st = "Inactive")))
           grow == IF searched /\ adm THEN
                     CASE row.b = "msgs"  -> {"srv"}
                       [] row.b = "resp"  -> {"r_cli"}
                       [] row.b = "inter" -> {"i_cli"}
                       [] OTHER           -> {}
                   ELSE {}
           hadDisc == (hist # {})
           newLatch ==
             IF st = "Inactive" /\ hadDisc THEN
               IF row.b = "inter" /\ MUT = "no_latch_on_i_disc" THEN latched ELSE TRUE
             ELSE latched
       IN /\ stored' = st
          /\ m3' = s3
          /\ reqAdm' = adm
          /\ rewrite' = rw
          /\ out' = IF rw THEN "refused_fast" ELSE "ok"
          /\ primaryBridgeWithheld' = WithholdsPrimaryBridge(row.b, adm)
          /\ primaryNativeDecl' = EmitsNativeSearchDecl(row.b, adm)
          /\ sentRaw' = raw
          /\ sentD2' = d2
          /\ hist' = IF ~rw THEN hist \cup grow ELSE hist
          /\ latched' = newLatch
          /\ sentWithDisc' = hadDisc
          /\ lastKind' = "primary"
          /\ lastB' = row.b
          /\ turns' = turns + 1
  /\ UNCHANGED <<row, sideBridgeWithheld, sideNativeDecl>>

SideCall ==
  /\ turns < MaxTurns
  /\ \E hasSearchable \in BOOLEAN :
       LET adm  == row.sst /\ hasSearchable
           st   == SettleMode(row, hasSearchable, hist, latched)
           s3   == IF MUT = "sidecall_forces_selected" /\ row.b = "inter" THEN "Selected" ELSE st
           keep == adm /\ row.b \in {"msgs", "resp"}
           rw   == (s3 = "Selected" /\ ~keep /\ hist # {})
       IN /\ stored' = st
          /\ m3' = s3
          /\ reqAdm' = adm
          /\ rewrite' = rw
          /\ out' = IF rw THEN "refused_fast" ELSE "ok"
          /\ primaryBridgeWithheld' = WithholdsPrimaryBridge(row.b, adm)
          /\ sideBridgeWithheld' = WithholdsSideBridge(row.b, adm)
          /\ primaryNativeDecl' = EmitsNativeSearchDecl(row.b, adm)
          /\ sideNativeDecl' = EmitsNativeSearchDecl(row.b, adm)
          /\ sentRaw' = FALSE
          /\ sentD2' = FALSE
          /\ sentWithDisc' = FALSE
          /\ lastKind' = "side"
          /\ lastB' = row.b
          /\ turns' = turns + 1
  /\ UNCHANGED <<row, hist, latched>>

StutterDone ==
  /\ turns = MaxTurns
  /\ UNCHANGED vars

Next == Switch \/ Compact \/ PrimaryTurn \/ SideCall \/ StutterDone
Spec == Init /\ [][Next]_vars

\* ======================= INVARIANTS ==========================================

\* P1: Interactions never resolves Selected (R23Turn + NativePlayback Inactive invariant)
InteractionsAlwaysInactive ==
  (lastB = "inter" /\ stored # "none") => stored = "Inactive"

\* P2: Selected only on Messages
SelectedOnlyMessages ==
  stored = "Selected" => lastB = "msgs"

\* P3: SiteAgreement / SiteAgreementU3 core invariants (MB_R23 + Site3Agree)
Site3Agree ==
  (out # "none") => (m3 = stored)

NoRewriteAfterSeal ==
  ~rewrite

SentSelectedImpliesAdmitted ==
  (out = "ok" /\ stored = "Selected") => reqAdm

MB_R23 == SentSelectedImpliesAdmitted /\ NoRewriteAfterSeal

\* P4: NativePlayback F2Safe — never emit D2 (including i_cli) under Selected Messages
NoD2UnderSelected ==
  ~(stored = "Selected" /\ lastB = "msgs" /\ sentD2)

NoMixedSend ==
  ~(stored = "Selected" /\ sentRaw /\ sentD2)

\* P5: Form latch sets whenever an Inactive primary turn sends with Discovery in history
LatchSetOnInactiveDiscovery ==
  (lastKind = "primary" /\ stored = "Inactive" /\ sentWithDisc) => latched

\* P6: No dual tool-search advertisement on admitted Interactions primary turns
NoDualSearchAd ==
  (lastKind = "primary" /\ lastB = "inter" /\ primaryNativeDecl) => primaryBridgeWithheld

\* P7: Auxiliary side-call prefix parity on admitted Interactions (side_call.rs:267)
SideCallPrefixParity ==
  (lastKind = "side" /\ lastB = "inter" /\ sideNativeDecl) => sideBridgeWithheld

AllSafe ==
  /\ InteractionsAlwaysInactive
  /\ SelectedOnlyMessages
  /\ Site3Agree
  /\ MB_R23
  /\ NoD2UnderSelected
  /\ NoMixedSend
  /\ LatchSetOnInactiveDiscovery
  /\ NoDualSearchAd
  /\ SideCallPrefixParity

\* ======================= WITNESSES (expected V on MUT="none") ================
W_ReachInteractionsDisc == ~("i_cli" \in hist)
W_ReachInteractionsSideCallWithheld == ~(lastKind = "side" /\ lastB = "inter" /\ sideBridgeWithheld)
W_ReachDemoteMessagesOnI == ~(lastKind = "primary" /\ lastB = "msgs" /\ reqAdm /\ "i_cli" \in hist /\ stored = "Inactive")
===============================================================================
