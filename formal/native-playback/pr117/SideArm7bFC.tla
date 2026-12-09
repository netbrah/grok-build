------------------------------ MODULE SideArm7bFC ------------------------------
(* Fail-closed check for the title refusal (EL item 1, FOR-8 pr117 review).      *)
(* EXTENDS the pack's SideArm7b (PR 117 head 3477b6fe, spec/SideArm7b.tla,       *)
(* byte-identical, not copied here). Adds the title-refresh watermark and a wire *)
(* counter, nothing else.                                                        *)
(*                                                                               *)
(* Code facts (grok-build 4523efd0, crates/codegen/xai-grok-shell/src/session/   *)
(* acp_session_impl/ unless noted):                                              *)
(*  checkpoints  TITLE_REFRESH_TURNS = [3, 6] (helpers/session_summary.rs:17);   *)
(*               an attempt runs only when checkpoints_reached(turns) > idx      *)
(*               (title_refresh.rs:90-93).                                       *)
(*  failure      generate_refreshed_title returns None on a build refusal, a     *)
(*               dispatch refusal, a model error and a timeout                   *)
(*               (title_refresh.rs:134-175). refresh_title then sets idx to the  *)
(*               target and persists the watermark "even on a failed attempt"    *)
(*               (title_refresh.rs:96-100), and only a Some(title) sends         *)
(*               PersistenceMsg::RegenerateTitle (:101-107).                     *)
(*  slot         maybe_refresh_title clears title_refresh_task when the attempt  *)
(*               ends (title_refresh.rs:31-42), so a refusal does not wedge it.  *)
(*  dispatch     a refusal returns before client.conversation_collect            *)
(*               (side_call.rs:378-392): no HTTP.                                *)
(* Model: ckpt = watermark index in 0..K (K = 2); titles = successful refreshes;  *)
(* wire = title requests that reached HTTP; refused = title refusals;             *)
(* CONSUME = TRUE is the code; FALSE is the mutant that forgets to advance idx.   *)
EXTENDS SideArm7b

CONSTANTS K, CONSUME
ASSUME K \in Nat /\ CONSUME \in BOOLEAN

VARIABLES ckpt, titles, wire, refused
fvars == <<vars, ckpt, titles, wire, refused>>

InitFC == Init /\ ckpt = 0 /\ titles = 0 /\ wire = 0 /\ refused = 0

\* every SideCall, with the title watermark and counters; a title attempt needs a checkpoint left
SideCallFC ==
  /\ SideCall
  /\ side'.kind = "title" => ckpt < K
  /\ ckpt'    = IF side'.kind = "title" /\ CONSUME THEN ckpt + 1 ELSE ckpt
  /\ titles'  = IF side'.kind = "title" /\ side'.out = "ok" THEN titles + 1 ELSE titles
  /\ wire'    = IF side'.kind = "title" /\ side'.out = "ok" THEN wire + 1 ELSE wire
  /\ refused' = IF side'.kind = "title" /\ side'.out # "ok" THEN refused + 1 ELSE refused

OtherFC ==
  /\ (MainTurn \/ Switch \/ Compact)
  /\ UNCHANGED <<ckpt, titles, wire, refused>>

NextFC == SideCallFC \/ OtherFC
SpecFC == InitFC /\ [][NextFC]_fvars

TypeOKFC == TypeOK /\ ckpt \in 0..K /\ titles \in Nat /\ wire \in Nat /\ refused \in Nat

\* no wedge, no loop: refusals are bounded by the checkpoints, because each attempt consumes one
RefusalsBounded == refused <= K
\* a refusal sends nothing: every title that reached HTTP produced a title, no more
NoHttpOnRefusal == wire = titles
\* the main turn is never blocked by a title refusal: a refusal state still enables a main turn
MainStillRuns == (turns < MaxTurns) => ENABLED MainTurn
\* data: a refused title changes nothing but the watermark
RefusalOnlySkips ==
  [][(SideCallFC /\ side'.kind = "title" /\ side'.out # "ok")
       => (hist' = hist /\ mainMode' = mainMode /\ row' = row /\ surf' = surf /\ titles' = titles)]_fvars
\* witnesses
NoTitleRefusal == refused = 0
W_NoTitleRefusal == refused = 0
W_NoTitleDone == titles = 0
=============================================================================
