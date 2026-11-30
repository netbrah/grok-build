---------------------------- MODULE ReplayCutover ----------------------------
(* F2: replay-mode coherence for a future Selected cutover over histories   *)
(* written under production Inactive. Code facts at                         *)
(* feat/catalogue-flip@e5a5ce0f (apex owes the refs.lock pin):              *)
(*   PRODUCTION_NATIVE_HISTORY_MODE = Inactive                              *)
(*     switch_projection.rs:145-168@e5a5ce0f                                *)
(*     "nothing here may send Selected before that cutover"                 *)
(* Seeds (HANDOFF-apex-harness-mac.md @1857e38; JUDGE/CATALOGUE-FLIP at     *)
(* grok-plans@d7222b7a, pin owed):                                          *)
(*   Inactive (D2, production) persists converted search (client-form       *)
(*   tool_use / tool_result with tool_reference; thinking may be split      *)
(*   across assistant messages).                                            *)
(*   Selected (K5/S6, unlanded) would send raw server_tool_use /            *)
(*   tool_search_tool_result.                                               *)
(* VARIANT is the unlanded cutover policy, not transcribed production code: *)
(*   "leave"    change mode only; converted hist is sent under Selected     *)
(*   "rewrite"  rewrite converted hist to raw, then send Selected           *)
(*   "refuse"   cutover is refused while converted hist remains             *)
(* AllowCutover = FALSE is production (mode stays Inactive).                *)
(* Provider rejection of a mixed request is NOT assumed; that is a wire     *)
(* question for ant-harness (F3). This model only reports whether a         *)
(* Selected send over Inactive-written history is reachable.                *)
EXTENDS Naturals

CONSTANTS
  VARIANT,        \* "leave" | "rewrite" | "refuse"
  AllowCutover    \* FALSE = production; TRUE = the future gate

ASSUME VARIANT \in {"leave", "rewrite", "refuse"}
ASSUME AllowCutover \in BOOLEAN

VARIABLES
  mode,           \* "Inactive" | "Selected"
  histForm,       \* "empty" | "converted" | "raw"
  cutover,        \* a Selected cutover has been attempted or taken
  lastSend,       \* "none" | "converted" | "raw" | "mixed"
  last,           \* "none" | "ok" | "refused"
  turns           \* writes so far, bound

vars == <<mode, histForm, cutover, lastSend, last, turns>>

TypeOK ==
  /\ mode \in {"Inactive", "Selected"}
  /\ histForm \in {"empty", "converted", "raw"}
  /\ cutover \in BOOLEAN
  /\ lastSend \in {"none", "converted", "raw", "mixed"}
  /\ last \in {"none", "ok", "refused"}
  /\ turns \in 0..3

Init ==
  /\ mode = "Inactive"
  /\ histForm = "empty"
  /\ cutover = FALSE
  /\ lastSend = "none"
  /\ last = "none"
  /\ turns = 0

\* Production Inactive write: converted form.
WriteInactive ==
  /\ mode = "Inactive"
  /\ histForm \in {"empty", "converted"}
  /\ turns < 3
  /\ histForm' = "converted"
  /\ turns' = turns + 1
  /\ last' = "ok"
  /\ lastSend' = "converted"
  /\ UNCHANGED <<mode, cutover>>

\* Selected write, only once the mode is already Selected and hist is
\* empty or already raw. A converted hist is the cutover case, not a
\* quiet Selected write.
WriteSelected ==
  /\ mode = "Selected"
  /\ histForm \in {"empty", "raw"}
  /\ turns < 3
  /\ histForm' = "raw"
  /\ turns' = turns + 1
  /\ last' = "ok"
  /\ lastSend' = "raw"
  /\ UNCHANGED <<mode, cutover>>

Cutover ==
  /\ AllowCutover
  /\ mode = "Inactive"
  /\ ~cutover
  /\ cutover' = TRUE
  /\ CASE VARIANT = "leave" ->
           /\ mode' = "Selected"
           /\ last' = "ok"
           /\ UNCHANGED <<histForm, lastSend, turns>>
       [] VARIANT = "rewrite" ->
           /\ mode' = "Selected"
           /\ histForm' = IF histForm = "converted" THEN "raw" ELSE histForm
           /\ last' = "ok"
           /\ UNCHANGED <<lastSend, turns>>
       [] VARIANT = "refuse" ->
           /\ IF histForm = "converted"
              THEN /\ last' = "refused"
                   /\ UNCHANGED <<mode, histForm, lastSend, turns>>
              ELSE /\ mode' = "Selected"
                   /\ last' = "ok"
                   /\ UNCHANGED <<histForm, lastSend, turns>>

\* A Selected send that still sees a converted hist is the mix the seeds
\* name. No provider accept/reject is recorded here.
SendSelectedOverHist ==
  /\ mode = "Selected"
  /\ histForm = "converted"
  /\ lastSend' = "mixed"
  /\ last' = "ok"
  /\ UNCHANGED <<mode, histForm, cutover, turns>>

Term ==
  /\ UNCHANGED vars

Next == WriteInactive \/ WriteSelected \/ Cutover \/ SendSelectedOverHist \/ Term
Spec == Init /\ [][Next]_vars

\* Production never leaves Inactive.
ProdStaysInactive == ~AllowCutover => mode = "Inactive"

\* A mixed send is a Selected request over Inactive-written (converted) hist.
NoMixedSend == lastSend # "mixed"

\* Refuse never takes Selected over a converted hist.
RefuseHoldsConverted ==
  (VARIANT = "refuse" /\ histForm = "converted") => mode = "Inactive"

\* Rewrite never leaves converted hist once Selected.
RewriteClearsConverted ==
  (VARIANT = "rewrite" /\ mode = "Selected") => histForm # "converted"

\* ---- witnesses (expected VIOLATED on the matching VARIANT) --------------

W_NoMixedSend              == lastSend # "mixed"
W_NoCutoverOverConverted   == ~(cutover /\ histForm = "converted" /\ mode = "Selected")
W_NoSelectedAfterWrite     == ~(mode = "Selected" /\ turns > 0)
W_NoProductionSelected     == mode = "Inactive"
=============================================================================
