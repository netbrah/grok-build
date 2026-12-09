---------------------------- MODULE SiteAgreementU3 ----------------------------
(* kp-u3 6927f506 variant of SiteAgreement.tla (separate module, SiteAgreement is unchanged).   *)
(* Adds SITE3 = "storedNoStep3" (storedPost with step 3 removed: the shape without the typed refusal; the *)
(* arm in which a post-seal rewrite is reachable, used by the NoRewriteAfterSeal vacuity check). *)
(* Adds SITE3 = "storedPost": the shape the code has at 6927f506 (apex ruling 4): the stored mode  *)
(* is selected from the POST-strip tool list (turn.rs strip before selector), site 3 branches on   *)
(* the STORED mode (sampler_turn.rs project_bound_bridge_declarations_stored; keep still comes from *)
(* request.search_admission), and a Selected-but-unadmitted bound build is refused once, typed,    *)
(* not retried (turn.rs native_history_selected_unadmitted). DEMOTE is not modelled here; R23Turn  *)
(* has it. Without DEMOTE "apex" and "storedPost" must give the same states (checked by the SAU     *)
(* cfgs against the SA ones). Everything else is verbatim SiteAgreement.                           *)
(* R2-3 / R2-2 coupling for the native-playback port. Derived from          *)
(* harness-lab work/hts-perrow/PerRowSites.tla (sha256 386192b9adb52760)    *)
(* with the xAI capability term DROPPED (user ruling 2026-11-30 03:53 ET: no        *)
(* xai_upstream / provably_non_xai; admission is per-row tool_search). At   *)
(* 5b1fcd2d the per-row input is still `supports_search_tool: bool` (sst);  *)
(* hs-u1 replaces it with tool_search = off|server|client at kp-int.        *)
(* One action = one primary turn. Code facts @5b1fcd2d:                     *)
(*   selector    : Messages /\ sst /\ has_searchable_tools                  *)
(*                 switch_projection.rs:227-246                             *)
(*   site1 stored: effective_tools BEFORE the strip, turn.rs:2990-3011      *)
(*   strip       : Messages /\ sst drops search_tool/use_tool, :3042-3048   *)
(*   site2       : bridge tool_definitions + LIVE config,                   *)
(*                 switch_projection.rs:249-275                             *)
(*   site3       : request.tools + binding config, sampler_turn.rs:503-508  *)
(*   admission   : sst /\ has_searchable(request.tools),                    *)
(*                 request_builder.rs:123-126; responses.rs:1188-1196       *)
(*   keep disc   : admitted /\ backend in {Responses, Messages},            *)
(*                 sampler_turn.rs:515-523 (else project_absent_bridge_group)*)
(*   seal check  : rewrite after seal -> StaleHistoryRace,                  *)
(*                 persistence.rs:1199-1201; retried 2x turn.rs:3222-3231   *)
(* SITE3 (R2-3 fix shape, apex's call; all modelled, none picked):          *)
(*   "own"       code today: site3 recomputes from request.tools            *)
(*   "stored"    naive "evaluate once": site3 reuses the site-1 bit         *)
(*   "poststrip" one value: stored mode AND admission from post-strip tools *)
(*   "apex"      apex @1e74f81 HANDOFF-apex-harness.md:19-23: poststrip     *)
(*               stored mode; site3 reads request.search_admission; a       *)
(*               Selected-but-unadmitted bound build fails once, typed,     *)
(*               not retried (step 3).                                      *)
(* FILTER: the bound build may declare FEWER tools than site 1's post-strip *)
(*   list (select_with_identity drops/defers MCP by row: actor/mod.rs:      *)
(*   103-105, native_tool_candidates.rs:153-173 per apex :13; not re-read). *)
(* R22: what a post-seal rewrite becomes: "race" (code) | "defect" (R2-2).  *)
EXTENDS Naturals

CONSTANTS SITE3, R22, MIDSWITCH, FILTER, MaxTurns
ASSUME SITE3 \in {"own", "stored", "poststrip", "apex", "storedPost", "storedNoStep3"} /\ FILTER \in BOOLEAN /\ R22 \in {"race", "defect"}

Backends == {"msgs", "resp", "cc"}
Rows == [b : Backends, sst : BOOLEAN]

VARIABLES row, cfgSel, e1, h2, h3, ha, stored, m2, m3, reqAdm, rewrite, out, hist, turns
vars == <<row, cfgSel, e1, h2, h3, ha, stored, m2, m3, reqAdm, rewrite, out, hist, turns>>

Sel(r, h) == r.b = "msgs" /\ r.sst /\ h          \* select_native_history
Md(p) == IF p THEN "Selected" ELSE "Inactive"

TypeOK ==
  /\ row \in Rows /\ {cfgSel, e1, h2, h3, ha, reqAdm, rewrite, hist} \subseteq BOOLEAN
  /\ {stored, m2, m3} \subseteq {"none", "Selected", "Inactive"}
  /\ out \in {"none", "ok", "retry_loop", "refused_fast"} /\ turns \in 0..MaxTurns

Init ==
  /\ row \in Rows /\ cfgSel = FALSE /\ e1 = FALSE /\ h2 = FALSE /\ h3 = FALSE /\ ha = FALSE
  /\ stored = "none" /\ m2 = "none" /\ m3 = "none"
  /\ reqAdm = FALSE /\ rewrite = FALSE /\ out = "none" /\ hist = FALSE /\ turns = 0

Turn ==
  /\ turns < MaxTurns
  /\ \E r \in Rows, c, x1, x2, x3, xa \in BOOLEAN :
       /\ x3 => x1                                   \* post-strip \subseteq effective
       /\ (r.b # "msgs" \/ ~r.sst) => (x3 = x1)      \* strip only on Messages /\ sst (turn.rs:3042-3048)
       /\ xa => x3                                   \* bound request.tools \subseteq post-strip
       /\ ~FILTER => (xa = x3)
       /\ row' = r /\ cfgSel' = c /\ e1' = x1 /\ h2' = x2 /\ h3' = x3 /\ ha' = xa
       /\ LET adm == r.sst /\ xa                     \* request_builder.rs:123-126 over request.tools
              s1  == IF SITE3 \in {"poststrip", "apex", "storedPost", "storedNoStep3"} THEN Sel(r, x3) ELSE Sel(r, x1)
              s2  == IF MIDSWITCH THEN c ELSE Sel(r, x2)
              s3  == CASE SITE3 = "own"  -> Sel(r, xa)         \* sampler_turn.rs:503-508
                       [] SITE3 = "apex" -> (r.b = "msgs" /\ adm) \* reads request.search_admission
                       [] OTHER -> s1
              enforce == SITE3 \in {"apex", "storedPost"} /\ s1 /\ ~adm   \* step 3: typed, not retried
              keep == adm /\ r.b \in {"msgs", "resp"}
              rw  == ~enforce /\ s3 /\ ~keep /\ hist
          IN /\ stored' = Md(s1) /\ m2' = Md(s2) /\ m3' = Md(s3) /\ reqAdm' = adm
             /\ rewrite' = rw
             \* a deterministic rewrite: "race" rebuilds 2x and fails (StaleHistoryRetry C3),
             \* "defect" refuses once, fatal (R2-2 required shape)
             /\ out' = IF enforce THEN "refused_fast"
                       ELSE IF ~rw THEN "ok" ELSE IF R22 = "race" THEN "retry_loop" ELSE "refused_fast"
             \* a server search can run only on an admitted Messages request
             /\ hist' \in IF adm /\ r.b = "msgs" /\ ~rw THEN {hist, TRUE} ELSE {hist}
  /\ turns' = turns + 1

Next == Turn
Spec == Init /\ [][Next]_vars

Live == turns > 0
SelectedImpliesAdmitted == Live => (stored = "Selected" => reqAdm)
NoRewriteAfterSeal == ~rewrite
\* merge-blocking R2-3 (directive :98): no Selected turn SENDS unadmitted, no post-seal rewrite
SentSelectedImpliesAdmitted == (Live /\ out = "ok" /\ stored = "Selected") => reqAdm
MB_R23 == SentSelectedImpliesAdmitted /\ NoRewriteAfterSeal
\* merge-blocking R2-2 (directive :97): a rewrite never enters the retry loop
MB_R22 == out # "retry_loop"
\* availability (not merge-blocking): a normal-flow turn is never refused
NoNormalFlowRefusal == out \notin {"retry_loop", "refused_fast"}
Site2Agree == Live => m2 = stored
\* witnesses (expected VIOLATED): discovery history and Selected are reachable
W_NoHist == ~hist
W_NoSelected == stored # "Selected"
=============================================================================
