---------------------------- MODULE CipherSwitch ----------------------------
(* apex ruling 14 (harness-lab swarm/native-playback/HANDOFF-apex-harness.md *)
(* :279-324@d9d937d): orphan (owner-None) reasoning may replay; NoOrphanReplay *)
(* (FormLatch) is retired and replaced by                                     *)
(*   NoForeignCiphertextAfterProjectedSwitch: after a projected switch, no    *)
(*   reasoning whose owner is not the target carries ciphertext.             *)
(* plus apex's two holes and øp's possible item 3.                           *)
(* Code facts @48d5b010 (feat/native-playback), paths under crates/codegen/:   *)
(*  switch     projection gated on !turn_in_flight && real model-id change    *)
(*             xai-grok-shell/src/session/acp_session_impl/model_switch.rs:  *)
(*             230,268-305 (h1 = :269); only caller of apply_switch_projection*)
(*             :298; CurrentModel persisted unconditionally :218-228          *)
(*  projection every Reasoning whose owner != Some(target) loses             *)
(*             encrypted_content (T0 keep only owner == target), except the  *)
(*             AZ->AZ mint-tag retain: xai-grok-sampling-types/src/          *)
(*             conversation/projection.rs:261-273,371-421                    *)
(*  owner      projection: next Assistant with a Some model_id, None ones    *)
(*             SKIPPED (projection.rs:354-363); encoder R8: nearest assistant,*)
(*             None counts (conversation/messages.rs:1145-1150,1527-1530)    *)
(*  R8         Messages only: suppress iff owner Some(m), m != request slug; *)
(*             owner-None never suppressed (messages.rs:1134-1144,1531)      *)
(*  orphans    doom-loop recovery Reasoning (may carry ciphertext) then      *)
(*             assistant(text) = None (xai-grok-sampler/src/                 *)
(*             doom_loop_recovery.rs:438-447,472-476); stored model_id is    *)
(*             Option + serde default (conversation.rs:513-514, :2284)       *)
(*  resume     load spawns on summary.current_model_id (xai-grok-shell/src/  *)
(*             agent/mvp_agent/session_setup.rs:1252,1269; agent_ops.rs:      *)
(*             4427-4428), then restore_persisted_model (:1377,1741-1793)    *)
(*             -> handlers/model_switch.rs:29,241 -> handle_set_session_model:*)
(*             projection iff resolved model != spawn model (fallback        *)
(*             :1859-1872 / no-family :1873-1906)                            *)
(* One item = one Reasoning + the assistant it joins (own = that assistant's *)
(* model_id). mint = the model that minted the ciphertext (ground truth).    *)
(* H1: mid-turn switch, no projection. H2: "off" | "skip" (apex's open case: *)
(* resume lands on another model, no projection) | "code" (48d5b010 path).   *)
(* R8: "on" (48d5b010) | "off" (øp 06:04, removal on Messages) | "item3"     *)
(* (keep the strip only for a non-Claude Some owner on Messages).            *)
(* MUT: "none" | "noProject" | "noneKept" (projection keeps owner-None).     *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MODELS, CLAUDE, AZ, H1, H2, R8, DOOM, PRE, AZKEEP, MUT, MaxItems, MaxSends, MaxSwitch
ASSUME CLAUDE \subseteq MODELS /\ AZ \subseteq MODELS /\ CLAUDE \cap AZ = {}
ASSUME H1 \in BOOLEAN /\ H2 \in {"off", "skip", "code"} /\ R8 \in {"on", "off", "item3"}
ASSUME DOOM \in BOOLEAN /\ PRE \in BOOLEAN /\ AZKEEP \in BOOLEAN
ASSUME MUT \in {"none", "noProject", "noneKept"}

Owners == MODELS \cup {"none"}
Tags == IF AZKEEP THEN BOOLEAN ELSE {FALSE}
Item == [own : Owners, mint : MODELS, ct : BOOLEAN, pre : BOOLEAN, tag : BOOLEAN]

VARIABLES cur, inTurn, hist, epoch, lastAct, wire, sends, switches, resumes, didWork
vars == <<cur, inTurn, hist, epoch, lastAct, wire, sends, switches, resumes, didWork>>

\* projection owner: first non-None own at or after i (projection.rs:358-363)
POwner(h, i) == LET s == {j \in i..Len(h) : h[j].own # "none"} IN
                IF s = {} THEN "none" ELSE h[CHOOSE j \in s : \A k \in s : j <= k].own

Keep(h, i, m) ==
  LET o == POwner(h, i) IN
  \/ MUT = "noProject"
  \/ o = m
  \/ (MUT = "noneKept" /\ o = "none")
  \/ (AZKEEP /\ m \in AZ /\ o \in AZ /\ h[i].tag)

Project(h, m) == [i \in 1..Len(h) |-> IF Keep(h, i, m) THEN [h[i] EXCEPT !.pre = TRUE]
                                       ELSE [h[i] EXCEPT !.ct = FALSE, !.pre = TRUE]]
MarkPre(h) == [i \in 1..Len(h) |-> [h[i] EXCEPT !.pre = TRUE]]

\* encoder suppression on the Messages arm (Claude target); Responses has no owner logic
Supp(o, m) == /\ m \in CLAUDE /\ o # "none"
              /\ CASE R8 = "on" -> o # m [] R8 = "item3" -> o \notin CLAUDE [] OTHER -> FALSE
Wire(h, m) == [i \in 1..Len(h) |-> [own |-> h[i].own, mint |-> h[i].mint, pre |-> h[i].pre,
                                    ct |-> h[i].ct /\ ~Supp(h[i].own, m)]]
Foreign(h, m) == \E i \in 1..Len(h) : h[i].ct /\ POwner(h, i) # m

Init ==
  /\ cur \in MODELS /\ inTurn = FALSE /\ epoch = "none" /\ lastAct = "init"
  /\ wire = << >> /\ sends = 0 /\ switches = 0 /\ resumes = 0 /\ didWork = FALSE
  \* pre-port session: every item owner-None, minted by the session's model (ResumePre)
  /\ hist \in {<< >>} \cup (IF PRE THEN UNION {[1..n -> [own : {"none"}, mint : {cur}, ct : BOOLEAN,
                                                pre : {FALSE}, tag : Tags]] : n \in 1..1}
                            ELSE {})

Begin == /\ ~inTurn /\ sends < MaxSends /\ inTurn' = TRUE /\ lastAct' = "begin"
         /\ UNCHANGED <<cur, hist, epoch, wire, sends, switches, resumes, didWork>>

\* one request; the response appends a reasoning item (normal, or a doom-loop orphan)
Send == /\ inTurn /\ sends < MaxSends /\ sends' = sends + 1
        /\ wire' = Wire(hist, cur) /\ lastAct' = "send"
        /\ \/ hist' = hist
           \/ /\ Len(hist) < MaxItems
              /\ \E t \in Tags, o \in (IF DOOM THEN {cur, "none"} ELSE {cur}) :
                   hist' = Append(hist, [own |-> o, mint |-> cur, ct |-> TRUE, pre |-> FALSE, tag |-> t])
        /\ UNCHANGED <<cur, inTurn, epoch, switches, resumes, didWork>>

End == /\ inTurn /\ inTurn' = FALSE /\ lastAct' = "end"
       /\ UNCHANGED <<cur, hist, epoch, wire, sends, switches, resumes, didWork>>

\* model_switch.rs:269-305: real model-id change, no turn in flight
Switch == /\ ~inTurn /\ switches < MaxSwitch /\ switches' = switches + 1
          /\ \E m \in MODELS \ {cur} :
               /\ cur' = m /\ hist' = Project(hist, m) /\ didWork' = Foreign(hist, m)
          /\ epoch' = "proj" /\ lastAct' = "switch"
          /\ UNCHANGED <<inTurn, wire, sends, resumes>>

\* h1: model_switch.rs:269 skips projection when turn_in_flight
MidSwitch == /\ H1 /\ inTurn /\ switches < MaxSwitch /\ switches' = switches + 1
             /\ \E m \in MODELS \ {cur} : cur' = m
             /\ hist' = MarkPre(hist) /\ epoch' = "unproj" /\ lastAct' = "midswitch"
             /\ didWork' = FALSE
             /\ UNCHANGED <<inTurn, wire, sends, resumes>>

\* h2: resume. "skip": lands on r with no projection; "code": projection iff r # spawn model
Resume == /\ H2 # "off" /\ ~inTurn /\ resumes = 0 /\ resumes' = 1 /\ lastAct' = "resume"
          /\ \E r \in MODELS :
               /\ cur' = r
               /\ IF r = cur THEN UNCHANGED <<hist, epoch>> /\ didWork' = FALSE
                  ELSE IF H2 = "skip"
                       THEN hist' = MarkPre(hist) /\ epoch' = "unproj" /\ didWork' = FALSE
                       ELSE hist' = Project(hist, r) /\ epoch' = "proj" /\ didWork' = Foreign(hist, r)
          /\ UNCHANGED <<inTurn, wire, sends, switches>>

Next == Begin \/ Send \/ End \/ Switch \/ MidSwitch \/ Resume
Spec == Init /\ [][Next]_vars

TypeOK == /\ cur \in MODELS /\ hist \in Seq(Item) /\ Len(hist) <= MaxItems
          /\ epoch \in {"none", "proj", "unproj"}

Sent == lastAct = "send"
Rides(x) == x.ct
\* ---- ruling 14, as worded (owner-None counts as "owner is not the target") -----------
NoForeignCiphertextAfterProjectedSwitch ==
  (Sent /\ epoch = "proj") => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].own = cur
\* same body, antecedent widened to any model change (holes in scope)
NFC_AnySwitch ==
  (Sent /\ epoch # "none") => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].own = cur
\* orphan-compatible reading: only items that existed at the last model change
NFC_Scoped ==
  (Sent /\ epoch = "proj") => \A i \in DOMAIN wire : (Rides(wire[i]) /\ wire[i].pre) => wire[i].own = cur
NFC_ScopedAny ==
  (Sent /\ epoch # "none") => \A i \in DOMAIN wire : (Rides(wire[i]) /\ wire[i].pre) => wire[i].own = cur
\* ground truth after a projected switch: no pre-switch ciphertext minted by another model rides
NoForeignMinterAfterProjectedSwitch ==
  (Sent /\ epoch = "proj") => \A i \in DOMAIN wire : (Rides(wire[i]) /\ wire[i].pre) => wire[i].mint = cur
\* ground truth: no ciphertext minted by another model rides (any target)
NoForeignMinterCt == Sent => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].mint = cur
\* the 400 hazard item 3 targets: a non-Claude ciphertext as a Claude signature
NoNonClaudeSig == (Sent /\ cur \in CLAUDE) => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].mint \in CLAUDE
\* ---- retired (kept for the record): FormLatch NoOrphanReplay, here on ciphertext --------
NoOrphanReplay_RETIRED == Sent => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].own # "none"
\* ---- non-vacuity witnesses (expected VIOLATED) --------------------------------------
W_ProjWork == ~(lastAct = "switch" /\ didWork)
W_OrphanCt == ~(Sent /\ \E i \in DOMAIN wire : Rides(wire[i]) /\ wire[i].own = "none")
W_OrphanCtAfterProj == ~(Sent /\ epoch = "proj" /\ \E i \in DOMAIN wire : Rides(wire[i]) /\ wire[i].own = "none")
W_SendAfterProj == ~(Sent /\ epoch = "proj" /\ \E i \in DOMAIN wire : wire[i].pre)
W_Mid == ~(Sent /\ epoch = "unproj")
=============================================================================
