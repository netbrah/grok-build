---------------------------- MODULE CipherSwitchR3 ----------------------------
(* FOR-8 r3 copy of CipherSwitch.tla@e35c0ef2 (that file is unchanged). adds:  *)
(*  IMPL "r2": the r2 send path exactly (CLEARALL picks implI / r2-implII).  *)
(*  IMPL "nmclr": faithful feat/h1-project@61e75ef5 implII. clears on       *)
(*   Applied/NoMatch/Ok only (switch_projection.rs:88-96,364-371); the     *)
(*   rewrite writes only when changed > 0 (xai-chat-state                  *)
(*   actor/mutations.rs:118-133), so a NoMatch consume clears with no      *)
(*   store write (apex add23 (1) B1).                                      *)
(*  IMPL "retry": implIII (apex add23 (1), HANDOFF-apex-harness.md:        *)
(*   1934-1987@d92d1ab): WriteFailed sets an unacked bit (shell memory);   *)
(*   while set, a NoMatch consume issues a forced whole-history write;     *)
(*   marker and bit clear only on an Ok ack. no cap, no refusal.           *)
(*  FAILMAX / FKINDS: failure budget and kinds (wf, au) for the send-path  *)
(*   write; r2 = 1 / {wf, au}.                                             *)
(*  COMPACT (item D, oai HANDOFF-oai-harness-sidecall.md@a431dae): the side *)
(*   window may be a compaction (S-B session_compact.rs:710, S-C           *)
(*   compaction.rs:1171). hook (SIDEHOOK) projects the request copy only.  *)
(*   success persists the compact OUTPUT (compaction.rs:1328,1463,2843@   *)
(*   61e75ef5): history := one compaction item minted by cur, memory and   *)
(*   store; marker untouched. failure (400 or CFAIL) installs nothing.     *)
(*   valid while store:false and no previous_response_id (client.rs:3165-  *)
(*   3167, responses.rs:472@61e75ef5).                                     *)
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
(* ruling 15 (HANDOFF-apex-harness.md:330-380@833b1e4):                       *)
(* OWNERFIX: "skip" (48d5b010, projection skips None assistants) | "nearest" *)
(*   (np-fix-orphan-owner: stop at the first assistant, None = foreign)      *)
(* POLICY: "switch" (code: project only at a between-turn switch/resume) |   *)
(*   "nextSend" (project at the first main send after an unprojected change) *)
(*   | "turnEnd" (project at the end of the turn that took the change)       *)
(* PEND: "mem" (the pending bit is in memory: lost on crash/resume) |        *)
(*   "persist" (derived from a stored projected-for model)                   *)
(* CRASH: a turn can die without its end hook. SIDE: an auxiliary send       *)
(*   (recap/title) rides the history with no hook (side_call.rs:209-222)     *)
(* r15 addenda (HANDOFF-apex-harness.md:382-487@d8a8462; oai                  *)
(* HANDOFF-oai-harness-cipherswitch.md@eda72aa, @13bc3d4, @65ab9ff; ant      *)
(* HANDOFF-ant-harness.md@57fe375):                                          *)
(* LEGACY: orphans are only legacy records (no model_id) present at load,    *)
(*   minted by any model; DOOM must be FALSE (doom-loop orphans are          *)
(*   Responses-only and request-local). LEGACY FALSE + DOOM = r14 generator. *)
(* GATE: send-time mint-tag gate on Responses (conversation.rs:133-169,       *)
(*   171-226): Retain same pin, RetainOptimistic both untagged, else Strip   *)
(*   (field only, item kept). PINCASE picks the row pins.                    *)
(* PROV400: foreign-provider ciphertext on the wire is a 400. Responses:      *)
(*   enc arm strips the payload and retries, 200, store untouched, repeats   *)
(*   (error.rs:627-667, retry.rs:98-144, request_task.rs:770-808). Messages: *)
(*   family 2 drops every Reasoning from payload and store, once            *)
(*   (error.rs:559-561, request_task.rs:739-769, mutations.rs:794-799).      *)
(* R8 "t4p": item3 + suppress owner-None on a Claude request (t4', pending)   *)
(* P5INIT: start = p5 (owner-None g1 item with ciphertext, on g1)             *)
(* addendum 3 (HANDOFF-apex-harness.md@ddbdb40): t4' WITHDRAWN (kept as the  *)
(* flagged R8 "t4p"); np-fix-orphan-owner dropped (OWNERFIX "nearest" kept   *)
(* as a variant). NEUT: the native neutral render puts Assistant(None)       *)
(* between a reasoning item and its Some owner (persistence.rs:457-458       *)
(* @48d5b010 = :400@f8d726aa; decoder order stream/messages.rs:1191-1199).   *)
(* encoder owner today = nearest assistant, None included (neut -> None).    *)
(* R8 "t4pp" (t4''): one shared skip-None helper (projection.rs:358-363,     *)
(* same at f8d726aa and 48d5b010); on a Claude request suppress a non-Claude *)
(* owner and a signed block with no Some owner.                              *)
(* INITCASE: "none" | "p5" | "n1" | "n2" | "n3" (fixed starts, see Init)      *)
(* FOR-8 r2: OWNERFIX "narrow" = add.5 narrowing on the shared helper          *)
(*   (HANDOFF-apex-harness.md:648@b032844): the scan stops at the next User /  *)
(*   ToolResult / System, so an item's owner is its own response's Some        *)
(*   assistant (neutral None skipped), else unresolved; projection treats      *)
(*   unresolved as foreign. pair with R8 "t4ppb" (encoder half, fail closed).  *)
(* FAM3: lenient Responses row (strict_responses_input false, oai @65ab9ff,     *)
(*   error.rs:562-566, request_task.rs:739-769, conversation.rs:1522-1570      *)
(*   @48d5b010): a reasoning item with a non-rs id (Claude-minted: xw_) is a   *)
(*   second 400 (family 3) after the enc strip-retry, then every Reasoning is   *)
(*   dropped from the store (persisted) and the retry 200s. drops3 counts it.  *)
(* PEND "impl": np-fix-h1-project @3fa7e079 (feat/h1-project): presence file   *)
(*   + in-memory mirror (switch_projection.rs:31,231-266); armed by a mid-turn *)
(*   model-id change (model_switch.rs:273-274); consumed before the main build *)
(*   (turn.rs:3137 -> switch_projection.rs:273-316, cleared :316); cleared by  *)
(*   an idle projected change (model_switch.rs:316); survives crash/resume;    *)
(*   side calls build without it (side_call.rs:1131).                          *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS MODELS, CLAUDE, AZ, H1, H2, R8, DOOM, PRE, AZKEEP, MUT, OWNERFIX, POLICY, PEND, CRASH, SIDE,
          LEGACY, GATE, PINCASE, PROV400, P5INIT, NEUT, INITCASE, FAM3, PFAIL, CLEARALL, SIDEHOOK,
          IMPL, FAILMAX, FKINDS, COMPACT, CFAIL, MaxItems, MaxSends, MaxSwitch
ASSUME CLAUDE \subseteq MODELS /\ AZ \subseteq MODELS /\ CLAUDE \cap AZ = {}
ASSUME H1 \in BOOLEAN /\ H2 \in {"off", "skip", "code"} /\ R8 \in {"on", "off", "item3", "t4p", "t4pp", "t4ppb"}
ASSUME DOOM \in BOOLEAN /\ PRE \in BOOLEAN /\ AZKEEP \in BOOLEAN /\ CRASH \in BOOLEAN /\ SIDE \in BOOLEAN
ASSUME MUT \in {"none", "noProject", "noneKept"} /\ OWNERFIX \in {"skip", "nearest", "narrow"} /\ FAM3 \in BOOLEAN /\ PFAIL \in BOOLEAN /\ CLEARALL \in BOOLEAN /\ SIDEHOOK \in BOOLEAN
ASSUME POLICY \in {"switch", "nextSend", "turnEnd"} /\ PEND \in {"mem", "persist", "impl"}
ASSUME LEGACY \in BOOLEAN /\ GATE \in BOOLEAN /\ PROV400 \in BOOLEAN /\ P5INIT \in BOOLEAN /\ (LEGACY => ~DOOM)
ASSUME NEUT \in BOOLEAN /\ INITCASE \in {"none", "p5", "n1", "n2", "n3"}
ASSUME PINCASE \in {"untagged", "same", "mismatch", "oneT", "oneI"}
\* row pins: oneT = only the (non-Claude) target row tagged; oneI = only the Claude (minting) rows tagged
PinOf(m) == CASE PINCASE = "same" -> "p1"
              [] PINCASE = "mismatch" -> IF m \in CLAUDE THEN "p1" ELSE "p2"
              [] PINCASE = "oneT" -> IF m \in CLAUDE THEN "none" ELSE "p1"
              [] PINCASE = "oneI" -> IF m \in CLAUDE THEN "p1" ELSE "none"
              [] OTHER -> "none"
GateKeep(tpin, mtag) == (tpin = mtag)   \* Retain (equal Some) or RetainOptimistic (both "none")
Prov(m) == IF m \in CLAUDE THEN "ant" ELSE "oai"

Owners == MODELS \cup {"none"}
Tags == IF AZKEEP THEN BOOLEAN ELSE {FALSE}
Item == [own : Owners, mint : MODELS, ct : BOOLEAN, pre : BOOLEAN, tag : BOOLEAN, mtag : {"none", "p1", "p2"},
             neut : BOOLEAN, open : BOOLEAN]
NoPj == [t0lost |-> FALSE, t0kept |-> FALSE, orphKept |-> FALSE, gateBypass |-> FALSE]

VARIABLES cur, inTurn, hist, epoch, lastAct, wire, sends, switches, resumes, didWork, pend, projFor, pj,
          errs, wipes, drops3, dur, fails, unacked
vars == <<cur, inTurn, hist, epoch, lastAct, wire, sends, switches, resumes, didWork, pend, projFor, pj,
          errs, wipes, drops3, dur, fails, unacked>>

\* projection owner. "skip": first non-None own at or after i (projection.rs:358-363@48d5b010).
\* "nearest": the item's own assistant, None included (= encoder, messages.rs:1149-1159,1527-1530)
POwner(h, i) == IF OWNERFIX = "narrow" THEN h[i].own ELSE
                IF OWNERFIX = "nearest" THEN (IF h[i].neut THEN "none" ELSE h[i].own) ELSE
                LET s == {j \in i..Len(h) : h[j].own # "none"} IN
                IF s = {} THEN "none" ELSE h[CHOOSE j \in s : \A k \in s : j <= k].own

Keep(h, i, m) ==
  LET o == POwner(h, i) IN
  \/ MUT = "noProject"
  \/ o = m
  \/ (MUT = "noneKept" /\ o = "none")
  \/ (AZKEEP /\ m \in AZ /\ o \in AZ /\ h[i].tag)

\* setPre: TRUE at a model change (items present at the change), FALSE for a hook pass
ProjectP(h, m, setPre) ==
  [i \in 1..Len(h) |-> [h[i] EXCEPT !.ct = (@ /\ Keep(h, i, m)), !.pre = (@ \/ setPre)]]
Project(h, m) == ProjectP(h, m, TRUE)
MarkPre(h) == [i \in 1..Len(h) |-> [h[i] EXCEPT !.pre = TRUE]]
ProjFacts(h, m) == LET p == ProjectP(h, m, FALSE) IN
  [t0lost |-> \E i \in 1..Len(h) : h[i].ct /\ h[i].own = m /\ ~p[i].ct,
   t0kept |-> \E i \in 1..Len(h) : h[i].ct /\ h[i].own = m /\ p[i].ct,
   orphKept |-> \E i \in 1..Len(h) : h[i].own = "none" /\ p[i].ct,
   gateBypass |-> m \in AZ /\ \E i \in 1..Len(h) : p[i].ct /\ h[i].own # m /\ ~(h[i].own \in AZ /\ h[i].tag)]

\* encoder suppression on the Messages arm (Claude target); Responses has no owner logic
\* skip-None forward owner (projection.rs:358-363): neutral and None assistants skipped
SOwner(h, i) == IF OWNERFIX = "narrow" THEN h[i].own ELSE
                LET s == {j \in i..Len(h) : h[j].own # "none"} IN
                IF s = {} THEN "none" ELSE h[CHOOSE j \in s : \A k \in s : j <= k].own
\* encoder owner today: nearest assistant, None included (messages.rs:1149-1159,1527-1530)
EOwner(h, i) == IF h[i].neut THEN "none" ELSE h[i].own
Supp(h, i, m) ==
  LET o == EOwner(h, i) IN
  /\ m \in CLAUDE
  /\ CASE R8 = "on" -> o # "none" /\ o # m
     [] R8 = "item3" -> o # "none" /\ o \notin CLAUDE
     [] R8 = "t4p" -> o = "none" \/ o \notin CLAUDE
     [] R8 = "t4pp" -> LET so == SOwner(h, i) IN (so # "none" /\ so \notin CLAUDE) \/ (so = "none" /\ h[i].ct)
     \* t4ppb (formal's candidate, not apex's): the lookup skips only the neutral render, never a
     \* legacy None; an item whose own record has no model_id stays unresolved (needs a neutral marker)
     [] R8 = "t4ppb" -> LET so == h[i].own IN (so # "none" /\ so \notin CLAUDE) \/ (so = "none" /\ h[i].ct)
     [] OTHER -> FALSE
\* send-time mint-tag gate: Responses path only (client.rs:4728-4737,4828-4837)
GStrip(x, m) == GATE /\ m \notin CLAUDE /\ ~GateKeep(PinOf(m), x.mtag)
Wire(h, m) == [i \in 1..Len(h) |-> [own |-> EOwner(h, i), mint |-> h[i].mint, pre |-> h[i].pre,
                                    tag |-> h[i].tag, sown |-> SOwner(h, i), sct |-> h[i].ct,
                                    neut |-> h[i].neut, open |-> h[i].open, mtag |-> h[i].mtag,
                                    ct |-> h[i].ct /\ ~Supp(h, i, m) /\ ~GStrip(h[i], m)]]
Bad(w, m) == PROV400 /\ \E i \in DOMAIN w : w[i].ct /\ Prov(w[i].mint) # Prov(m)
\* family 3 on a lenient Responses row: any Claude-minted (non-rs id) reasoning item in the payload
Id3(w, m) == PROV400 /\ FAM3 /\ m \notin CLAUDE /\ \E i \in DOMAIN w : w[i].mint \in CLAUDE
Foreign(h, m) == \E i \in 1..Len(h) : h[i].ct /\ POwner(h, i) # m
NeedProj == IF PEND = "persist" THEN projFor # cur ELSE pend

Init ==
  /\ cur \in MODELS /\ inTurn = FALSE /\ epoch = "none" /\ lastAct = "init"
  /\ wire = << >> /\ sends = 0 /\ switches = 0 /\ resumes = 0 /\ didWork = FALSE
  /\ pend = FALSE /\ projFor = cur /\ pj = NoPj /\ errs = 0 /\ wipes = 0 /\ drops3 = 0 /\ fails = 0 /\ unacked = FALSE
  \* r14 generator: pre-port item owner-None, minted by the session's model (ResumePre).
  \* LEGACY: a legacy record with no model_id, minted by any model. P5INIT: exactly p5.
  /\ LET It(o, m, nt) == [own |-> o, mint |-> m, ct |-> TRUE, pre |-> FALSE, tag |-> FALSE, mtag |-> "none",
                           neut |-> nt, open |-> FALSE] IN
     CASE P5INIT \/ INITCASE = "p5" -> cur = "g1" /\ hist = <<It("none", "g1", FALSE)>>
       \* n1: reasoning(g1, signed), neutral Assistant(None), Assistant(Some(g1)); Claude request
       [] INITCASE = "n1" -> cur = "c1" /\ hist = <<It("g1", "g1", TRUE)>>
       \* n2: reasoning(c1, signed), neutral Assistant(None), Assistant(Some(c1)); c1 request
       [] INITCASE = "n2" -> cur = "c1" /\ hist = <<It("c1", "c1", TRUE)>>
       \* n3: trailing signed reasoning with no Some owner; Claude request
       [] INITCASE = "n3" -> cur = "c1" /\ hist \in {<<It("none", m, FALSE)>> : m \in MODELS}
       [] OTHER -> hist \in {<< >>} \cup (IF PRE THEN UNION {[1..n -> [own : {"none"}, mint : IF LEGACY THEN MODELS ELSE {cur},
                                     ct : BOOLEAN, pre : {FALSE}, tag : Tags, mtag : {"none"}, neut : {FALSE},
                                     open : {FALSE}]] : n \in 1..1}
                                 ELSE {})
  /\ dur = hist

Begin == /\ ~inTurn /\ sends < MaxSends /\ inTurn' = TRUE /\ lastAct' = "begin" /\ pj' = NoPj
         /\ hist' = [i \in 1..Len(hist) |-> [hist[i] EXCEPT !.open = FALSE]]
         /\ dur' = [i \in 1..Len(dur) |-> [dur[i] EXCEPT !.open = FALSE]]
         /\ UNCHANGED <<cur, epoch, wire, sends, switches, resumes, didWork, pend, projFor, errs, wipes, drops3, fails, unacked>>

\* one main request; POLICY nextSend projects first. the response appends a reasoning item
\* PFAIL (gap A, switch_projection.rs:186-217,309-316@3fa7e079): the send-path projection's outcome
\* is not returned. "ok" = Applied/NoMatch (memory and store); "wf" = WriteFailed (stripped in memory,
\* not persisted: xai-chat-state persistence.rs:5338-5341@3fa7e079); "au" = ActorUnavailable (nothing).
\* CLEARALL TRUE = as implemented (marker cleared on every outcome); FALSE = cleared on ok only.
Send == /\ inTurn /\ sends < MaxSends /\ sends' = sends + 1
        /\ LET hook == POLICY = "nextSend" /\ NeedProj
               nomatch == ProjectP(hist, cur, FALSE) = hist
               \* does this consume issue a store write? r2: always (ok writes h0); nmclr: only when
               \* the projection changes memory; retry: also a forced write while unacked
               writes == hook /\ CASE IMPL = "r2" -> TRUE
                                    [] IMPL = "nmclr" -> ~nomatch
                                    [] IMPL = "retry" -> ~nomatch \/ unacked IN
           \* failure budget: FAILMAX writes may fail, with kinds FKINDS
           \E oc \in (IF writes /\ PFAIL /\ fails < FAILMAX THEN {"ok"} \cup FKINDS ELSE {"ok"}) :
           LET h0 == IF hook /\ oc # "au" THEN ProjectP(hist, cur, FALSE) ELSE hist
               d0 == IF writes /\ oc = "ok" THEN h0 ELSE dur
               clr == hook /\ CASE IMPL = "r2" -> (CLEARALL \/ oc = "ok")
                                 [] IMPL = "nmclr" -> oc = "ok"
                                 [] IMPL = "retry" -> oc = "ok" /\ (writes \/ ~unacked) IN
           /\ wire' = Wire(h0, cur) /\ lastAct' = "send"
           /\ pj' = IF hook /\ oc # "au" THEN ProjFacts(hist, cur) ELSE NoPj
           /\ epoch' = IF hook /\ oc # "au" THEN "proj" ELSE epoch
           /\ fails' = fails + (IF oc = "ok" THEN 0 ELSE 1)
           /\ pend' = IF clr THEN FALSE ELSE pend
           /\ projFor' = IF clr THEN cur ELSE projFor
           /\ unacked' = IF IMPL = "retry" /\ hook
                            THEN (IF oc = "wf" THEN TRUE ELSE IF clr THEN FALSE ELSE unacked)
                            ELSE unacked
           \* 400 on foreign-provider ciphertext: Messages = family 2 (drop all Reasoning, stored);
           \* Responses = enc arm (payload-only strip, retry 200; store keeps it -> repeats);
           \* FAM3: non-rs id on a lenient row = second 400, every Reasoning dropped (stored)
           /\ LET bad == Bad(Wire(h0, cur), cur)
                  id3 == Id3(Wire(h0, cur), cur)
                  wipe == (bad /\ cur \in CLAUDE) \/ id3
                  h1s == IF wipe THEN << >> ELSE h0
                  d1s == IF wipe THEN << >> ELSE d0 IN
              /\ errs' = errs + (IF bad THEN 1 ELSE 0) + (IF id3 THEN 1 ELSE 0)
              /\ wipes' = wipes + (IF bad /\ cur \in CLAUDE THEN 1 ELSE 0)
              /\ drops3' = drops3 + (IF id3 THEN 1 ELSE 0)
              /\ \/ hist' = h1s /\ dur' = d1s
                 \/ /\ Len(h1s) < MaxItems /\ Len(d1s) < MaxItems
                    /\ \E t \in Tags, o \in (IF DOOM THEN {cur, "none"} ELSE {cur}),
                          nt \in (IF NEUT THEN BOOLEAN ELSE {FALSE}) :
                         LET new == [own |-> o, mint |-> cur, ct |-> TRUE, pre |-> FALSE, tag |-> t,
                                     mtag |-> IF GATE THEN PinOf(cur) ELSE "none",
                                     neut |-> nt /\ o # "none", open |-> TRUE] IN
                         \* the response item is appended in memory and to the stored file
                         hist' = Append(h1s, new) /\ dur' = Append(d1s, new)
        /\ UNCHANGED <<cur, inTurn, switches, resumes, didWork>>

\* auxiliary send (recap / title): same history, same row. SIDEHOOK (optional, øp 10:05
\* sitrep.md:59@eb4f0ff, brief pending oai): with the marker armed, project only the side call's
\* copy (no store write, marker untouched)
SideSend == /\ SIDE /\ sends < MaxSends /\ sends' = sends + 1
            /\ LET hs == IF SIDEHOOK /\ NeedProj THEN ProjectP(hist, cur, FALSE) ELSE hist
                   e  == (IF Bad(Wire(hs, cur), cur) THEN 1 ELSE 0) + (IF Id3(Wire(hs, cur), cur) THEN 1 ELSE 0) IN
               /\ wire' = Wire(hs, cur) /\ lastAct' = "side" /\ pj' = NoPj
               \* side-call error handling not modelled: counts the 400, no store effect (unverified)
               /\ errs' = errs + e
               /\ \/ UNCHANGED <<hist, dur>>                       \* btw/title, or a failed compact
                  \/ /\ COMPACT /\ e = 0                            \* compact success: persist the OUTPUT
                     /\ \E ok \in (IF CFAIL THEN BOOLEAN ELSE {TRUE}) :
                          /\ ok
                          /\ LET out == [own |-> cur, mint |-> cur, ct |-> TRUE, pre |-> FALSE, tag |-> FALSE,
                                         mtag |-> IF GATE THEN PinOf(cur) ELSE "none", neut |-> FALSE,
                                         open |-> FALSE] IN
                             hist' = <<out>> /\ dur' = <<out>>
            /\ UNCHANGED <<cur, inTurn, epoch, switches, resumes, didWork, pend, projFor, wipes, drops3, fails, unacked>>

End == /\ inTurn /\ inTurn' = FALSE /\ lastAct' = "end"
       /\ LET hook == POLICY = "turnEnd" /\ NeedProj IN
          /\ hist' = IF hook THEN ProjectP(hist, cur, FALSE) ELSE hist
          /\ dur' = IF hook THEN hist' ELSE dur
          /\ pj' = IF hook THEN ProjFacts(hist, cur) ELSE NoPj
          /\ epoch' = IF hook THEN "proj" ELSE epoch
          /\ pend' = IF hook THEN FALSE ELSE pend
          /\ projFor' = IF hook THEN cur ELSE projFor
       /\ UNCHANGED <<cur, wire, sends, switches, resumes, didWork, errs, wipes, drops3, fails, unacked>>

\* a turn dies without its end hook (process exit); the in-memory pending bit is lost
Crash == /\ CRASH /\ inTurn /\ inTurn' = FALSE /\ lastAct' = "crash" /\ pj' = NoPj
         /\ pend' = (PEND = "impl" /\ pend)   \* impl: the presence file survives process death
         /\ hist' = dur   \* restart reloads the stored file
         /\ unacked' = FALSE   \* the bit is shell memory
         /\ UNCHANGED <<cur, dur, epoch, wire, sends, switches, resumes, didWork, projFor, errs, wipes, drops3, fails>>

\* model_switch.rs:269-305: real model-id change, no turn in flight
Switch == /\ ~inTurn /\ switches < MaxSwitch /\ switches' = switches + 1
          /\ \E m \in MODELS \ {cur} :
               /\ cur' = m /\ hist' = Project(hist, m) /\ dur' = hist' /\ didWork' = Foreign(hist, m)
               /\ pj' = ProjFacts(hist, m) /\ projFor' = m
          /\ epoch' = "proj" /\ lastAct' = "switch" /\ pend' = FALSE
          /\ UNCHANGED <<inTurn, wire, sends, resumes, errs, wipes, drops3, fails, unacked>>

\* h1: model_switch.rs:269 skips projection when turn_in_flight
MidSwitch == /\ H1 /\ inTurn /\ switches < MaxSwitch /\ switches' = switches + 1
             /\ \E m \in MODELS \ {cur} : cur' = m
             /\ hist' = MarkPre(hist) /\ dur' = MarkPre(dur) /\ epoch' = "unproj" /\ lastAct' = "midswitch"
             /\ didWork' = FALSE /\ pend' = TRUE /\ pj' = NoPj
             /\ UNCHANGED <<inTurn, wire, sends, resumes, projFor, errs, wipes, drops3, fails, unacked>>

\* h2: resume. "skip": lands on r with no projection; "code": projection iff r # spawn model
Resume == /\ H2 # "off" /\ ~inTurn /\ resumes = 0 /\ resumes' = 1 /\ lastAct' = "resume"
          /\ \E r \in MODELS :
               /\ cur' = r
               /\ pend' = (PEND = "impl" /\ pend /\ ~(r # cur /\ H2 = "code"))
               \* resume is a new process: it loads the stored file (dur), not the old memory
               /\ IF r = cur THEN /\ hist' = dur /\ dur' = dur /\ UNCHANGED <<epoch, projFor>>
                                 /\ didWork' = FALSE /\ pj' = NoPj
                  ELSE IF H2 = "skip"
                       THEN /\ hist' = MarkPre(dur) /\ dur' = hist' /\ epoch' = "unproj" /\ didWork' = FALSE
                            /\ pj' = NoPj /\ UNCHANGED projFor
                       ELSE /\ hist' = Project(dur, r) /\ dur' = hist' /\ epoch' = "proj" /\ didWork' = Foreign(dur, r)
                            /\ pj' = ProjFacts(dur, r) /\ projFor' = r
          /\ unacked' = FALSE
          /\ UNCHANGED <<inTurn, wire, sends, switches, errs, wipes, drops3, fails>>

Next == Begin \/ Send \/ SideSend \/ End \/ Crash \/ Switch \/ MidSwitch \/ Resume
Spec == Init /\ [][Next]_vars

TypeOK == /\ cur \in MODELS /\ hist \in Seq(Item) /\ Len(hist) <= MaxItems /\ dur \in Seq(Item)
          /\ epoch \in {"none", "proj", "unproj"} /\ projFor \in MODELS

Sent == lastAct \in {"send", "side"}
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
\* ---- ruling 15 item 1: NFC_ScopedAny with carve-outs A and B (the adopted invariant) ----
\* A: AZ->AZ retain, owner Some(az), target az, gate Retain/RetainOptimistic (projection.rs:391-392,413-418)
CarveA(x) == x.own \in AZ /\ cur \in AZ /\ x.tag
\* B: Claude->Claude on Messages after an UNPROJECTED change only (øp 06:04 + 07:04)
CarveB(x) == epoch = "unproj" /\ cur \in CLAUDE /\ x.own \in CLAUDE
NFC_R15 ==
  (Sent /\ epoch # "none") => \A i \in DOMAIN wire :
     (Rides(wire[i]) /\ wire[i].pre /\ wire[i].own # cur) => (CarveA(wire[i]) \/ CarveB(wire[i]))
\* NFC_R15 read with t4''s shared helper as "owner" (forward, skip-None = sown), FOR-8 P2
CarveAH(x) == x.sown \in AZ /\ cur \in AZ /\ x.tag
CarveBH(x) == epoch = "unproj" /\ cur \in CLAUDE /\ x.sown \in CLAUDE
NFC_R15H ==
  (Sent /\ epoch # "none") => \A i \in DOMAIN wire :
     (Rides(wire[i]) /\ wire[i].pre /\ wire[i].sown # cur) => (CarveAH(wire[i]) \/ CarveBH(wire[i]))
\* ground truth after a projected switch: no pre-switch ciphertext minted by another model rides
NoForeignMinterAfterProjectedSwitch ==
  (Sent /\ epoch = "proj") => \A i \in DOMAIN wire : (Rides(wire[i]) /\ wire[i].pre) => wire[i].mint = cur
\* ground truth: no ciphertext minted by another model rides (any target)
NoForeignMinterCt == Sent => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].mint = cur
\* the 400 hazard item 3 targets: a non-Claude ciphertext as a Claude signature
NoNonClaudeSig == (Sent /\ cur \in CLAUDE) => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].mint \in CLAUDE
\* ---- np-fix-orphan-owner tests (r15 item 2), checked at every projection pass -------------
\* o1 (RED): an owner-None reasoning with ciphertext is stripped by a projection (no T0 via a later Some)
O1_OrphanStripped == ~pj.orphKept
\* o2 (pin): owner Some(target) with ciphertext stays T0 verbatim
O2_T0Kept == ~pj.t0lost
\* o3 (RED): on an AZ target every kept foreign ciphertext went through the gate (Some(az) + Retain)
O3_GateNotBypassed == ~pj.gateBypass
\* ---- retired (kept for the record): FormLatch NoOrphanReplay, here on ciphertext --------
NoOrphanReplay_RETIRED == Sent => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].own # "none"
\* ---- non-vacuity witnesses (expected VIOLATED) --------------------------------------
W_ProjWork == ~(lastAct = "switch" /\ didWork)
W_OrphanCt == ~(Sent /\ \E i \in DOMAIN wire : Rides(wire[i]) /\ wire[i].own = "none")
W_OrphanCtAfterProj == ~(Sent /\ epoch = "proj" /\ \E i \in DOMAIN wire : Rides(wire[i]) /\ wire[i].own = "none")
W_SendAfterProj == ~(Sent /\ epoch = "proj" /\ \E i \in DOMAIN wire : wire[i].pre)
W_Mid == ~(Sent /\ epoch = "unproj")
W_T0 == ~pj.t0kept
W_CarveB == ~(Sent /\ \E i \in DOMAIN wire : Rides(wire[i]) /\ wire[i].pre /\ wire[i].own # cur /\ CarveB(wire[i]))
W_Hook == ~(lastAct \in {"send", "end"} /\ pj # NoPj)
W_Side == ~(lastAct = "side" /\ epoch = "unproj")
\* ---- r15 addenda: provider 400 cost view (PROV400) ---------------------------------
No400 == errs = 0
Err1 == errs <= 1
Err2 == errs <= 2
NoWipe == wipes = 0
NoDrop3 == drops3 = 0
Drop1 == drops3 <= 1
Err3 == errs <= 3
\* finding 7 corrected: no Claude-minted ciphertext on a Responses send
NoClaudeCtOnResponses == (Sent /\ cur \notin CLAUDE) => \A i \in DOMAIN wire : Rides(wire[i]) => wire[i].mint \notin CLAUDE
\* p5 (np-fix-h1-project, RED): an owner-None non-Claude-minted item carries no ciphertext on a Claude send
P5_NoOrphanSig == (Sent /\ cur \in CLAUDE) =>
   \A i \in DOMAIN wire : (wire[i].own = "none" /\ wire[i].mint \notin CLAUDE) => ~Rides(wire[i])
\* ---- addendum 3: t4'' tests (n1 RED, n2 pin, n3 RED) and r13 under the encoder rule --------
\* n1: a non-Claude-owned (skip-None owner) signed block behind a neutral None is not forwarded to Claude
N1_NoForeignBehindNeutral == (Sent /\ cur \in CLAUDE) =>
   \A i \in DOMAIN wire : (wire[i].neut /\ wire[i].sown \notin CLAUDE /\ wire[i].sown # "none") => ~Rides(wire[i])
\* n2: a Claude-owned signed block behind a neutral None IS forwarded to a Claude request
N2_ClaudeBehindNeutralKept == (Sent /\ cur \in CLAUDE) =>
   \A i \in DOMAIN wire : (wire[i].neut /\ wire[i].sown \in CLAUDE /\ wire[i].sct /\ ~GStrip(wire[i], cur)) => Rides(wire[i])
\* n3: a signed block with no Some owner is not forwarded to Claude
N3_NoOwnerlessSig == (Sent /\ cur \in CLAUDE) =>
   \A i \in DOMAIN wire : wire[i].sown = "none" => ~Rides(wire[i])
\* r13 (restated from ThinkingCap CapNeverDropsOpenTurn): owner suppression never drops signed
\* Claude-minted, Claude-owned reasoning of the open turn on a Claude request
R13_OpenTurnClaudeKept == (Sent /\ cur \in CLAUDE) =>
   \A i \in DOMAIN wire : (wire[i].open /\ wire[i].sct /\ wire[i].mint \in CLAUDE /\ wire[i].sown \in CLAUDE) => Rides(wire[i])
\* FOR-8 P4: a Claude-minted ciphertext is in the Responses request's history after h1 (gate input reachable)
W_GateSeen == ~(Sent /\ cur \notin CLAUDE /\ epoch = "unproj" /\ \E i \in DOMAIN wire : wire[i].sct /\ wire[i].mint \in CLAUDE)
W_Neut == ~(Sent /\ cur \in CLAUDE /\ \E i \in DOMAIN wire : wire[i].neut /\ wire[i].sct)
W_ForcedWrite == ~(IMPL = "retry" /\ unacked /\ pend /\ ProjectP(hist, cur, FALSE) = hist)   \* a NoMatch consume will force a write
W_Compact == ~(lastAct = "side" /\ Len(hist) = 1 /\ hist[1].open = FALSE /\ hist[1].own = cur /\ ~pend)
W_P5Reach == ~(Sent /\ cur \in CLAUDE /\ epoch = "unproj" /\ \E i \in DOMAIN wire : wire[i].own = "none")
=============================================================================
