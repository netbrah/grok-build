------------------------- MODULE SiteAgreementVac -------------------------
(* FOR-8 pr117 review, item (2): is NoRewriteAfterSeal vacuous in the apex / storedPost arms?   *)
(* Root module over SiteAgreementU3 (so apex and storedPost run unchanged). Adds one invariant:  *)
(* RwShapeAbsent is the rewrite guard WITHOUT its history conjunct, written over the state:     *)
(*   rw == ~enforce /\ s3 /\ ~keep /\ hist   (SiteAgreement.tla Turn)                           *)
(*   s3 = (m3 = "Selected"); keep = reqAdm /\ row.b in {msgs, resp};                            *)
(*   enforce = (stored = "Selected" /\ ~reqAdm) in the arms that have step 3.                   *)
(* If RwShapeAbsent holds, the rewrite is disabled structurally, not merely because hist is     *)
(* false, and NoRewriteAfterSeal holds for every MaxTurns.                                       *)
EXTENDS SiteAgreementU3
RwShapeAbsent ==
  ~( m3 = "Selected"
     /\ ~(reqAdm /\ row.b \in {"msgs", "resp"})
     /\ ~(SITE3 \in {"apex", "storedPost"} /\ stored = "Selected" /\ ~reqAdm) )
=============================================================================
